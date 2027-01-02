// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded x86-64 to ARM64 Dynamic Binary Translation (DBT) engine for Xenora.
//!
//! Compiles decoded x86-64 basic blocks to native Apple Silicon ARM64 machine code,
//! executes them in a W^X code cache, and manages host-service dispatch and fallbacks.

use crate::arm64::{
    Arm64Assembler, Condition, SP, X0, X1, X2, X3, X4, X5, X6, X9, X10, X11, X12, X13, X14, X15,
    X16, X17, X19, X20, X21, X29, X30, XZR,
};
use crate::cpu::{CpuState, ExecutionResult, ExitReason, RFlags, Register};
use crate::dbt_cache::{
    CacheBenchmarkSnapshot, CacheError, CacheIdentity, CachedTranslation,
    PersistentTranslationCache,
};
use crate::dbt_pressure::{
    CachePressure, MemoryProfile, PressureSample, current_pressure, watch_host_pressure,
};
use crate::jit::{JitBlock, JitBranchSite, JitError, SharedCodeArena};
use std::sync::Arc;
use crate::memory::{GuestMemory, MemoryError, MemoryPermissions, SharedMemory};
use crate::memory_ledger;
use crate::x86_decode::{
    Encoding, Insn, MAX_INSTRUCTION_LEN, MemOperand, RegOperand, RmOperand, Segment, decode,
};
use crate::x86_exec;
use crate::x86_table::{FORMS, Op, lane_binary_rule};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Instant;

const MAX_BLOCK_INSTRUCTIONS: usize = 64;

/// Minimum guest instructions a scheduled slice must execute before a
/// `wait_hint` (PAUSE/MWAITX or a taken polling-loop backedge) may end
/// it. A hint is not a yield: guest spin counts are calibrated for a
/// ~30-cycle PAUSE, so ending the slice at the first hint turns every
/// spin iteration into a full scheduler turn (wake pass, pumps, thread
/// table) and collapses throughput, delaying the lock holder's release
/// path in wall time even though turn order is unchanged. The slice
/// budget (the scheduler quantum) already bounds work per turn, so
/// hints only break the slice once it has done meaningful work.
const WAIT_HINT_MIN_SLICE_INSTRUCTIONS: usize = 64;

include!("dbt_parts/diagnostics.rs");
include!("dbt_parts/profile.rs");
include!("dbt_parts/cache.rs");
#[path = "dbt_parts/hybrid.rs"]
mod hybrid;
include!("dbt_parts/access.rs");
#[path = "dbt_parts/windows.rs"]
pub(crate) mod windows;

/// Guest RIPs registered programmatically for execution counting (see
/// [`register_watch_rip`]), merged with the `XENORA_WATCH_RIPS` env list at
/// the first dispatch and after new registrations. Registration is idempotent per RIP and cannot be
/// undone: a watch set only grows within a process.
static WATCH_RIP_REGISTRY: std::sync::Mutex<
    Vec<(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)>,
> = std::sync::Mutex::new(Vec::new());
/// Bumped on every registration so a running dispatcher rebuilds its merged
/// snapshot when a load registers a new RIP mid-run.
static WATCH_RIP_REGISTRY_VERSION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Register `rip` in the DBT watch-RIP set: block entries at that guest RIP
/// increment its counter and log `[watch-rip]` on the first hit and every
/// 1000th thereafter, with the same semantics as an `XENORA_WATCH_RIPS`
/// entry. A RIP already watched (by env list or an earlier registration)
/// keeps its existing counter.
pub(crate) fn register_watch_rip(rip: u64) {
    if env_watch_rips().iter().any(|(r, _)| *r == rip) {
        return;
    }
    let mut registry = WATCH_RIP_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if registry.iter().any(|(r, _)| *r == rip) {
        return;
    }
    registry.push((
        rip,
        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    ));
    drop(registry);
    WATCH_RIP_REGISTRY_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Whether `rip` is in the programmatic watch registry (test seam).
#[cfg(test)]
pub(crate) fn watch_rip_registered(rip: u64) -> bool {
    WATCH_RIP_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|(r, _)| *r == rip)
}

fn env_watch_rips() -> &'static [(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)] {
    static ENV_WATCH_RIPS: std::sync::OnceLock<
        Vec<(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)>,
    > = std::sync::OnceLock::new();
    ENV_WATCH_RIPS
        .get_or_init(|| {
            std::env::var("XENORA_WATCH_RIPS")
                .map(|v| {
                    v.split(',')
                        .filter_map(|p| {
                            u64::from_str_radix(p.trim().trim_start_matches("0x"), 16)
                                .ok()
                                .map(|rip| {
                                    (
                                        rip,
                                        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                                    )
                                })
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
        .as_slice()
}

fn parse_watch_hex_text(text: &str) -> Option<u64> {
    u64::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
}

fn parse_watch_hex_env(name: &str) -> Option<u64> {
    std::env::var_os(name)
        .and_then(|value| value.to_str().map(str::to_owned))
        .and_then(|text| parse_watch_hex_text(&text))
}

/// Optional RCX filter for `[watch-rip-regs]`: when
/// `XENORA_WATCH_RIP_RCX` names a hex guest address, regs also print on
/// hits whose RCX equals it (past the first-8 cap), so a specific call
/// site's arguments stay visible without flooding the log.
fn watch_rip_rcx_filter() -> Option<u64> {
    static FILTER: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *FILTER.get_or_init(|| parse_watch_hex_env("XENORA_WATCH_RIP_RCX"))
}

/// Optional RSI filter for `[watch-rip-regs]`, the RSI counterpart of
/// [`watch_rip_rcx_filter`]. The graph apply entry carries the node
/// hash in RSI (live w69: sequential registration indices with
/// per-hit hashes), so `XENORA_WATCH_RIP_RSI=0x8512cc92` isolates one
/// node's apply past the regs cap.
fn watch_rip_rsi_filter() -> Option<u64> {
    static FILTER: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *FILTER.get_or_init(|| parse_watch_hex_env("XENORA_WATCH_RIP_RSI"))
}

/// How many hits per watched RIP print registers before the RCX/RSI
/// filters take over (default 8). `XENORA_WATCH_RIP_REGS_MAX` overrides.
fn watch_rip_regs_cap() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var_os("XENORA_WATCH_RIP_REGS_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(8)
    })
}

/// When `XENORA_WATCH_RIP_DEREF_R8=1`, each printed `[watch-rip-regs]`
/// line is followed by the first four qwords at R8 — the descriptor
/// argument slot at the graph apply entry — so desc[0] is observable
/// without a stack VA watch (which floods on lock-frame traffic).
fn watch_rip_deref_r8() -> bool {
    static DEREF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEREF.get_or_init(|| std::env::var_os("XENORA_WATCH_RIP_DEREF_R8").is_some_and(|v| v == "1"))
}

/// Dependency-container trace (diagnostic). `XENORA_DEP_TRACE_RIP` names
/// a live guest block address — the accumulator entry `0x1413ec8b0` —
/// and `XENORA_DEP_TRACE_MAX` caps the printed lines (default 256).
///
/// `0x1413ec8b0(rcx=value, edx=flag)` fetches the current dependency
/// container from thread-local state and appends `rcx` to its last
/// element:
///
/// ```
/// 1412ec210: mov %gs:0x58, %rax     ; per-thread root
/// 1412ec219: mov (%rax), %rax
/// 1412ec21c: mov 0x128(%rax), %rax  ; container
/// (add_dep) mov 0x3c(%rax), %ecx   ; element count
///            mov 0x40(%rax), %rax   ; element table
///            dec %ecx
///            mov (%rax,%rcx,8), %rcx
///            jmp 0x141903010        ; insert into that element
/// ```
///
/// A count of zero makes `dec` index `-1`, so the append lands on
/// `table[-1]` — an edge silently lost rather than an error. The trace
/// resolves the same chain from `gs_base` and samples the count, the
/// table, the last element, the word a zero-count read would consume,
/// and the two register arguments.
fn dep_trace_rip() -> Option<u64> {
    static RIP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RIP.get_or_init(|| parse_watch_hex_env("XENORA_DEP_TRACE_RIP"))
}

fn dep_trace_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var_os("XENORA_DEP_TRACE_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(256)
    })
}

fn dep_trace_before_block(cpu: &crate::cpu::CpuState, memory: &GuestMemory, rip: Option<u64>) {
    static HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(rip) = rip else {
        return;
    };
    if cpu.rip != rip {
        return;
    }
    let n = HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= dep_trace_max() {
        if n == dep_trace_max() {
            eprintln!("[dep-trace] cap reached rip={rip:#x} hits={}", n + 1);
        }
        return;
    }
    let read = |addr: u64| memory.read_u64(addr).unwrap_or(0);
    let gs_root = { cpu.gs_base };
    let tls_root = read(gs_root.wrapping_add(0x58));
    let ctx = read(tls_root);
    let container = read(ctx.wrapping_add(0x128));
    let count = memory
        .read_u32(container.wrapping_add(0x3c))
        .unwrap_or(u32::MAX);
    let table = read(container.wrapping_add(0x40));
    let last = if count == 0 {
        0
    } else {
        read(table.wrapping_add(u64::from(count - 1) * 8))
    };
    // What a zero-count `dec`/index would consume: `table[-1]`.
    let underflow = read(table.wrapping_sub(8));
    let hits = n + 1;
    let arg0 = cpu.get(crate::cpu::Register::Rcx);
    let arg1 = cpu.get(crate::cpu::Register::Rdx);
    eprintln!(
        "[dep-trace] rip={rip:#x} hits={hits} rcx={arg0:#x} rdx={arg1:#x} gs={gs_root:#x} tls={tls_root:#x} ctx={ctx:#x} cont={container:#x} count={count} table={table:#x} last={last:#x} underflow={underflow:#x}"
    );
}

/// Dependency-notification trace (diagnostic). `XENORA_NOTIFY_TRACE_RIP`
/// names a live guest block address and `XENORA_NOTIFY_TRACE_MAX` caps
/// the printed lines (default 4096).
///
/// Aimed at `0x1413ec8b0`'s counterpart in the submitter,
/// `0x144e53880(ctx, node, flag)`: the guest's "one dependency
/// satisfied" notification. It decrements the node's remaining counter
/// at `+0xcb` (and unsatisfied at `+0xcc` when `flag` is zero), then —
/// when the counter reaches zero and the requirement mask at
/// `+0xe4`/`+0xe1`/`+0xe2` passes against the node's environment at
/// `+0x80` — claims the node in the pool bitmap and returns 1. The
/// trace samples the RDX node at entry: publish key at `+0xdc`, total
/// `+0xc9`, satisfied `+0xca`, remaining `+0xcb`, unsatisfied `+0xcc`,
/// dependent count at `+0x98`, kind byte `+0xe0`, requirement mask
/// `+0xe4`, pool index `+0xce`, state `+0xf0`, admission byte `+0xf4`
/// and reverse-flag byte `+0xf8`, plus the R8 flag argument and the
/// first four dependent keys from the array at `+0x90`.
fn notify_trace_rip() -> Option<u64> {
    static RIP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RIP.get_or_init(|| parse_watch_hex_env("XENORA_NOTIFY_TRACE_RIP"))
}

fn notify_trace_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var_os("XENORA_NOTIFY_TRACE_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(4096)
    })
}

fn notify_trace_before_block(cpu: &crate::cpu::CpuState, memory: &GuestMemory, rip: Option<u64>) {
    static HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(rip) = rip else {
        return;
    };
    if cpu.rip != rip {
        return;
    }
    let n = HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= notify_trace_max() {
        if n == notify_trace_max() {
            eprintln!("[notify-trace] cap reached rip={rip:#x} hits={}", n + 1);
        }
        return;
    }
    let node = cpu.get(crate::cpu::Register::Rdx);
    let flag = cpu.get(crate::cpu::Register::R8);
    let u8_at = |off: u64| memory.read_u8(node.wrapping_add(off)).unwrap_or(0xff);
    let u16_at = |off: u64| memory.read_u16(node.wrapping_add(off)).unwrap_or(0xffff);
    let key = memory.read_u32(node.wrapping_add(0xdc)).unwrap_or(u32::MAX);
    let deps_ptr = memory.read_u64(node.wrapping_add(0x90)).unwrap_or(0);
    let dep_cnt = u16_at(0x98);
    let mut dep_keys = String::new();
    if deps_ptr != 0 {
        for i in 0..4u64 {
            if u64::from(dep_cnt) <= i {
                break;
            }
            let dep = memory.read_u64(deps_ptr.wrapping_add(i * 8)).unwrap_or(0);
            let dep_key = if dep == 0 {
                0
            } else {
                memory.read_u32(dep.wrapping_add(0xdc)).unwrap_or(0)
            };
            if !dep_keys.is_empty() {
                dep_keys.push(',');
            }
            dep_keys.push_str(&format!("{dep_key:#x}@{dep:#x}"));
        }
    }
    let hits = n + 1;
    eprintln!(
        "[notify-trace] rip={rip:#x} hits={hits} teb={:#x} node={node:#x} key={key:#x} flag={flag:#x} c9={} ca={} cb={} cc={} dcnt98={} e0={:#x} e4={:#x} ce={:#x} f0={:#x} f4={:#x} f8={:#x} deps=[{dep_keys}]",
        cpu.gs_base,
        u8_at(0xc9),
        u8_at(0xca),
        u8_at(0xcb),
        u8_at(0xcc),
        dep_cnt,
        u8_at(0xe0),
        u16_at(0xe4),
        u16_at(0xce),
        memory.read_u32(node.wrapping_add(0xf0)).unwrap_or(u32::MAX),
        u8_at(0xf4),
        u8_at(0xf8),
    );
}

/// Dependent-walk trace (diagnostic). `XENORA_WALK_TRACE_RIP` names the
/// completed-node walk entry (`0x144e53760` in the title image) and
/// `XENORA_WALK_TRACE_MAX` caps the printed lines (default 512).
///
/// The walk is what turns one completed node into notifications of its
/// dependents: at entry RDX is the completed node and R8 the flag the
/// submitter passes (nonzero for the ordinary pending-list kinds). For
/// each dependent index it first sets the done bit in the node's `+0xa0`
/// bit array and then calls the notification entry, so a dependent whose
/// bit already reads set is skipped silently on every later walk of the
/// same node. The trace samples the TEB of the walking thread, the
/// completed node's publish key `+0xdc`, dependent count `+0x98`,
/// admission byte `+0xf4`, the first two done-bit words, and for the
/// first dependents the array pointer `+0x90`, the dependent's key and
/// counters, its done bit and its per-dependent kind byte `+0xc0`.
fn walk_trace_rip() -> Option<u64> {
    static RIP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RIP.get_or_init(|| parse_watch_hex_env("XENORA_WALK_TRACE_RIP"))
}

fn walk_trace_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var_os("XENORA_WALK_TRACE_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(512)
    })
}

fn walk_trace_before_block(cpu: &crate::cpu::CpuState, memory: &GuestMemory, rip: Option<u64>) {
    static HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(rip) = rip else {
        return;
    };
    if cpu.rip != rip {
        return;
    }
    let n = HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= walk_trace_max() {
        if n == walk_trace_max() {
            eprintln!("[walk-trace] cap reached rip={rip:#x} hits={}", n + 1);
        }
        return;
    }
    let node = cpu.get(crate::cpu::Register::Rdx);
    let flag = cpu.get(crate::cpu::Register::R8);
    let u8_at = |addr: u64, off: u64| memory.read_u8(addr.wrapping_add(off)).unwrap_or(0xff);
    let u16_at = |addr: u64, off: u64| memory.read_u16(addr.wrapping_add(off)).unwrap_or(0xffff);
    let u64_at = |addr: u64, off: u64| memory.read_u64(addr.wrapping_add(off)).unwrap_or(0);
    let key = memory.read_u32(node.wrapping_add(0xdc)).unwrap_or(u32::MAX);
    let count = u16_at(node, 0x98);
    let admit = u8_at(node, 0xf4);
    let done0 = u64_at(node, 0xa0);
    let done1 = u64_at(node, 0xa8);
    let deps_ptr = u64_at(node, 0x90);
    let mut deps = String::new();
    if deps_ptr != 0 {
        for i in 0..8u64 {
            if u64::from(count) <= i {
                break;
            }
            let dep = u64_at(deps_ptr, i * 8);
            let dep_key = if dep == 0 {
                0
            } else {
                memory.read_u32(dep.wrapping_add(0xdc)).unwrap_or(u32::MAX)
            };
            let done = if i < 64 {
                (done0 >> i) & 1
            } else {
                (done1 >> (i - 64)) & 1
            };
            if !deps.is_empty() {
                deps.push(',');
            }
            let _ = std::fmt::Write::write_fmt(
                &mut deps,
                format_args!(
                    "{dep_key:#x}:d{done}:k{}:cb{}:cc{}@{dep:#x}",
                    u8_at(node, 0xc0 + i),
                    u8_at(dep, 0xcb),
                    u8_at(dep, 0xcc),
                ),
            );
        }
    }
    // The node builder skips its explicit zeroing of the done-bit words at
    // `+0xa0..+0xb7` when the thread allocator's `+0x1448` word is nonzero,
    // so that word (read through `gs:0x58`) decides whether a fresh node's
    // done bits start at zero or at recycled heap bytes.
    let tls_root = memory.read_u64(cpu.gs_base.wrapping_add(0x58)).unwrap_or(0);
    let alloc_zeroed = memory.read_u64(tls_root.wrapping_add(0x1448)).unwrap_or(0);
    let hits = n + 1;
    eprintln!(
        "[walk-trace] rip={rip:#x} hits={hits} teb={:#x} tls={tls_root:#x} z1448={alloc_zeroed:#x} node={node:#x} key={key:#x} flag={flag:#x} dcnt98={count} f4={admit} done=[{done0:#x},{done1:#x}] deps=[{deps}]",
        cpu.gs_base,
    );
}

/// Waiter trace (diagnostic). `XENORA_WAIT_TRACE_RIP` names one or more
/// live guest code ranges and `XENORA_WAIT_TRACE_MAX` caps the printed
/// lines (default 512). The syntax is comma-separated single addresses or
/// inclusive `lo:hi` ranges, so a whole wait-manager entry can be armed
/// instead of one instruction that a given run may never execute. The hook
/// is emitted into the translated instruction stream at every covered RIP
/// (see `Emitter::wait_trace`), so linked/chained execution is counted.
/// At each hit it prints the general registers and, for the four
/// pointer-shaped arguments, the fields that identify a job node
/// (`+0xdc` publish key, `+0xf0` state/refcount, `+0xe0` kind, `+0x80`
/// owner, `+0x50` body), a wait block (`+0x0` run function, `+0xb` wait
/// class, `+0x100` waited-on owner, `+0x108`/`+0x110` thread wait
/// registration, `+0xb0` wait callback, `+0xcc`/`+0xd0` object list) and
/// the wait descriptor in RSI. The addresses are title-specific but
/// supplied by the caller.
fn wait_trace_ranges() -> &'static [std::ops::RangeInclusive<u64>] {
    static RANGES: std::sync::OnceLock<Vec<std::ops::RangeInclusive<u64>>> =
        std::sync::OnceLock::new();
    RANGES.get_or_init(|| {
        std::env::var("XENORA_WAIT_TRACE_RIP")
            .ok()
            .map(|spec| {
                spec.split(',')
                    .filter_map(|token| {
                        let token = token.trim();
                        match token.split_once(':') {
                            Some((lo, hi)) => {
                                let lo = parse_watch_hex_text(lo)?;
                                let hi = parse_watch_hex_text(hi)?;
                                (lo <= hi).then_some(lo..=hi)
                            }
                            None => {
                                let at = parse_watch_hex_text(token)?;
                                Some(at..=at)
                            }
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Whether `rip` is one of the traced waiter RIPs.
fn wait_trace_covers(rip: u64) -> bool {
    wait_trace_ranges().iter().any(|range| range.contains(&rip))
}

fn wait_trace_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var_os("XENORA_WAIT_TRACE_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(512)
    })
}

/// The sampling body of the waiter trace, called from the emitted in-block
/// hook (`wait_trace_instruction`) with the RIP that is about to execute.
fn wait_trace_sample(cpu: &crate::cpu::CpuState, memory: &GuestMemory, rip: u64) {
    // The cap is per guest thread (TEB), not per run: one thread's long
    // boot-time parse (the main thread walking the descriptor graph) must
    // not consume the budget of the thread under investigation, which may
    // start minutes later. Tracing is opt-in, so the map is only touched
    // when the hook is emitted.
    static HITS: std::sync::Mutex<std::collections::BTreeMap<u64, u64>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let teb = cpu.gs_base;
    let n = {
        let mut counts = HITS.lock().expect("wait trace counters");
        let n = counts.entry(teb).or_insert(0);
        let seen = *n;
        *n = n.saturating_add(1);
        seen
    };
    if n >= wait_trace_max() {
        if n == wait_trace_max() {
            eprintln!(
                "[wait-trace] cap reached teb={teb:#x} rip={rip:#x} hits={}",
                n + 1
            );
        }
        return;
    }
    use crate::cpu::Register;
    let reg = |r: Register| cpu.get(r);
    let u8_at = |addr: u64, off: u64| memory.read_u8(addr.wrapping_add(off)).unwrap_or(0xff);
    let u32_at = |addr: u64, off: u64| memory.read_u32(addr.wrapping_add(off)).unwrap_or(u32::MAX);
    let u64_at = |addr: u64, off: u64| memory.read_u64(addr.wrapping_add(off)).unwrap_or(0);
    // One summary per pointer-shaped register: node fields and wait-block
    // fields overlap in offset space, so both are printed and the reader
    // tells them apart by the value.
    let summary = |name: &str, addr: u64| {
        if addr == 0 {
            return format!("{name}=0");
        }
        // Wait-block object list: each entry is a refcounted waitable the
        // block waits on (and releases when it runs). Its own header at
        // `+0` names the object type; `+0xa0`/`+0xa4` are the reference
        // counts and `+0x90`/`+0x40` its teardown callbacks.
        let count = u32_at(addr, 0xcc);
        let list = u64_at(addr, 0xd0);
        let mut objects = String::new();
        if list != 0 {
            for i in 0..4u64 {
                if u64::from(count) <= i {
                    break;
                }
                let object = u64_at(list, i * 8);
                use std::fmt::Write as _;
                let _ = write!(
                    objects,
                    ",o{i}={object:#x}[t={:#x},a0={:#x},a4={:#x},f90={:#x},f40={:#x}]",
                    u64_at(object, 0),
                    u32_at(object, 0xa0),
                    u32_at(object, 0xa4),
                    u64_at(object, 0x90),
                    u64_at(object, 0x40),
                );
            }
        }
        // `desc8`/`desc1c` follow the descriptor's own `[+0x8]` pointer to
        // its type word (`+0x1c`), the byte the variant dispatcher switches
        // on; for objects of other shapes they are just two more sampled
        // fields.
        let desc = u64_at(addr, 0x8);
        format!(
            "{name}={addr:#x}[fn={:#x},k={:#x},f0={:#x},e0={:#x},own={:#x},body={:#x},w100={:#x},m108={:#x},i110={:#x},cb={:#x},cnt={:#x},cls={:#x},flags8={:#x},c={:#x},d={:#x},self18={:#x},rc12c={:#x},desc8={desc:#x},desc1c={:#x}{objects}]",
            u64_at(addr, 0),
            u32_at(addr, 0xdc),
            u32_at(addr, 0xf0),
            u8_at(addr, 0xe0),
            u64_at(addr, 0x80),
            u64_at(addr, 0x50),
            u64_at(addr, 0x100),
            u64_at(addr, 0x108),
            u64_at(addr, 0x110),
            u64_at(addr, 0xb0),
            u32_at(addr, 0xcc),
            u8_at(addr, 0xb),
            desc,
            u32_at(addr, 0xc),
            u32_at(addr, 0xd),
            u64_at(addr, 0x18),
            u32_at(addr, 0x12c),
            u8_at(desc, 0x1c),
        )
    };
    // The wait descriptor (RSI at registration): flags at `+8`, object at
    // `+0`, inherited-list count at `+0xc`, wait class sources at
    // `+0x10`/`+0x14`, the state test at `+0x18`, and the owner object at
    // `+0x20`.
    let rsi = reg(Register::Rsi);
    let descriptor = if rsi == 0 {
        String::new()
    } else {
        format!(
            "[desc rsi={rsi:#x} obj0={:#x} flags8={:#x} cnt_c={:#x} w10={:#x} w14={:#x} st18={:#x} own20={:#x}]",
            u64_at(rsi, 0),
            u64_at(rsi, 0x8),
            u32_at(rsi, 0xc),
            u32_at(rsi, 0x10),
            u32_at(rsi, 0x14),
            u32_at(rsi, 0x18),
            u64_at(rsi, 0x20),
        )
    };
    let hits = n + 1;
    eprintln!(
        "[wait-trace] rip={rip:#x} hits={hits} teb={:#x} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} r8={:#x} r9={:#x} rsp={:#x}",
        cpu.gs_base,
        reg(Register::Rax),
        reg(Register::Rbx),
        reg(Register::Rcx),
        reg(Register::Rdx),
        reg(Register::Rsi),
        reg(Register::Rdi),
        reg(Register::R8),
        reg(Register::R9),
        reg(Register::Rsp),
    );
    eprintln!(
        "[wait-trace]   {} {} {} {} {}",
        summary("rax", reg(Register::Rax)),
        summary("rbx", reg(Register::Rbx)),
        summary("rcx", reg(Register::Rcx)),
        summary("rdx", reg(Register::Rdx)),
        descriptor,
    );
}

/// Singleton-walk trace (diagnostic). `XENORA_SING_TRACE_RIP` names a
/// live guest block address and `XENORA_SING_TRACE_MAX` caps lines
/// (default 4096). At the traced entry it prints the callee-saved
/// registers (RBX/RBP/R12-R15) plus the guest singleton at live VA
/// `0x15abcd238`: its count at `+0x4`, table pointer at `+0x8`, and for
/// the first three table entries (stride 0xc0) the key word at `+0x90`,
/// next index at `+0x94` and flag byte at `+0xa1`.
fn sing_trace_rip() -> Option<u64> {
    static RIP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RIP.get_or_init(|| parse_watch_hex_env("XENORA_SING_TRACE_RIP"))
}

fn sing_trace_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var_os("XENORA_SING_TRACE_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(4096)
    })
}

fn sing_trace_before_block(cpu: &crate::cpu::CpuState, memory: &GuestMemory, rip: Option<u64>) {
    static HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(rip) = rip else {
        return;
    };
    if cpu.rip != rip {
        return;
    }
    let n = HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= sing_trace_max() {
        if n == sing_trace_max() {
            eprintln!("[sing-trace] cap reached rip={rip:#x} hits={}", n + 1);
        }
        return;
    }
    use crate::cpu::Register;
    let reg = |r: Register| cpu.get(r);
    let hits = n + 1;
    let sing = memory.read_u64(0x15abcd238).unwrap_or(0);
    let count = if sing == 0 {
        0
    } else {
        memory.read_u32(sing.wrapping_add(4)).unwrap_or(0)
    };
    let table = if sing == 0 {
        0
    } else {
        memory.read_u64(sing.wrapping_add(8)).unwrap_or(0)
    };
    let mut ents = String::new();
    if table != 0 {
        for i in 0..3u64 {
            let e = table.wrapping_add(i * 0xc0);
            let k = memory.read_u32(e.wrapping_add(0x90)).unwrap_or(0);
            let nx = memory.read_u32(e.wrapping_add(0x94)).unwrap_or(0) as i32;
            let fl = memory.read_u8(e.wrapping_add(0xa1)).unwrap_or(0xff);
            if !ents.is_empty() {
                ents.push(' ');
            }
            ents.push_str(&format!("[{i} k={k:#x} nx={nx} f={fl:#x}]"));
        }
    }
    let rsi_val = reg(Register::Rsi);
    let (rsi_cap, rsi_cnt, rsi_ptr) = if rsi_val == 0 {
        (0, 0, 0)
    } else {
        (
            memory.read_u32(rsi_val).unwrap_or(0),
            memory.read_u32(rsi_val.wrapping_add(4)).unwrap_or(0),
            memory.read_u64(rsi_val.wrapping_add(8)).unwrap_or(0),
        )
    };
    let (f4a, f5a, f6a, f7a, f92) = if rsi_val == 0 {
        (0, 0, 0, 0, 0)
    } else {
        (
            memory.read_u16(rsi_val.wrapping_add(0x4a)).unwrap_or(0),
            memory.read_u16(rsi_val.wrapping_add(0x5a)).unwrap_or(0),
            memory.read_u16(rsi_val.wrapping_add(0x6a)).unwrap_or(0),
            memory.read_u16(rsi_val.wrapping_add(0x7a)).unwrap_or(0),
            memory.read_u16(rsi_val.wrapping_add(0x92)).unwrap_or(0),
        )
    };
    let (s98, sa7) = if rsi_val == 0 {
        (0, 0)
    } else {
        (
            memory.read_u64(rsi_val.wrapping_add(0x98)).unwrap_or(0),
            memory.read_u8(rsi_val.wrapping_add(0xa7)).unwrap_or(0),
        )
    };
    let rsp_now = reg(Register::Rsp);
    let stk62 = memory.read_u16(rsp_now.wrapping_add(0x62)).unwrap_or(0);
    let stk52 = memory.read_u16(rsp_now.wrapping_add(0x52)).unwrap_or(0);
    let stk42 = memory.read_u16(rsp_now.wrapping_add(0x42)).unwrap_or(0);
    let stk32 = memory.read_u16(rsp_now.wrapping_add(0x32)).unwrap_or(0);
    let stk58 = memory.read_u64(rsp_now.wrapping_add(0x58)).unwrap_or(0);
    let stk48v = memory.read_u64(rsp_now.wrapping_add(0x48)).unwrap_or(0);
    let stk_ac = memory.read_u32(rsp_now.wrapping_add(0xac)).unwrap_or(0);
    let stk_b0 = memory.read_u64(rsp_now.wrapping_add(0xb0)).unwrap_or(0);
    let stk_bc = memory.read_u32(rsp_now.wrapping_add(0xbc)).unwrap_or(0);
    let stk_c0 = memory.read_u64(rsp_now.wrapping_add(0xc0)).unwrap_or(0);
    eprintln!(
        "[sing-trace] rip={rip:#x} hits={hits} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} rsp={:#x} rbp={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x} rsicap={rsi_cap} rsicnt={rsi_cnt} rsiptr={rsi_ptr:#x} f4a={f4a} f5a={f5a} f6a={f6a} f7a={f7a} f92={f92} s98={s98:#x} sa7={sa7:#x} stk62={stk62} stk52={stk52} stk42={stk42} stk32={stk32} stk58={stk58:#x} stk48={stk48v:#x} stkac={stk_ac} stkb0={stk_b0:#x} stkbc={stk_bc} stkc0={stk_c0:#x} sing={sing:#x} cnt={count} tab={table:#x} {ents}",
        reg(Register::Rax),
        reg(Register::Rbx),
        reg(Register::Rcx),
        reg(Register::Rdx),
        reg(Register::Rsi),
        reg(Register::Rdi),
        reg(Register::Rsp),
        reg(Register::Rbp),
        reg(Register::R12),
        reg(Register::R13),
        reg(Register::R14),
        reg(Register::R15),
    );
}

fn watch_rip_registry_version() -> u64 {
    WATCH_RIP_REGISTRY_VERSION.load(std::sync::atomic::Ordering::Relaxed)
}

/// Graph node field trace (diagnostic). `XENORA_NODE_TRACE_RIP` names a
/// live guest block address — the graph executor entry — and
/// `XENORA_NODE_TRACE_MAX` caps the printed lines (default 512). At each
/// hit the object in RCX is sampled: the completion callback `+0x50`,
/// the dependent-walk byte `+0xd8`, the dependent count `+0x72`, the
/// dependency bookkeeping `+0xc9/+0xca/+0xcb/+0xcc`, the pool index
/// `+0xce`, the pending word `+0x8`, and the state word `+0xf0`,
/// alongside RDX/R8/R9. The executor is the single funnel every graph
/// node passes through, and the nodes themselves are heap objects whose
/// address changes between otherwise identical launches, so a fixed VA
/// watch cannot reach these fields across runs while this hook can.
fn node_trace_rip() -> Option<u64> {
    static RIP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RIP.get_or_init(|| parse_watch_hex_env("XENORA_NODE_TRACE_RIP"))
}

fn node_trace_max() -> u64 {
    static MAX: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var_os("XENORA_NODE_TRACE_MAX")
            .and_then(|value| value.to_str().map(str::to_owned))
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(512)
    })
}

/// Print one `[node-trace]` line when the current block entry is the
/// traced address. Returns immediately for every other block.
fn node_trace_before_block(cpu: &crate::cpu::CpuState, memory: &GuestMemory, rip: Option<u64>) {
    static HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(rip) = rip else {
        return;
    };
    if cpu.rip != rip {
        return;
    }
    let n = HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= node_trace_max() {
        if n == node_trace_max() {
            eprintln!("[node-trace] cap reached rip={rip:#x} hits={}", n + 1);
        }
        return;
    }
    let node = cpu.get(crate::cpu::Register::Rcx);
    let u8_at = |off: u64| memory.read_u8(node.wrapping_add(off)).unwrap_or(0xff);
    let u16_at = |off: u64| memory.read_u16(node.wrapping_add(off)).unwrap_or(0xffff);
    let u32_at = |off: u64| memory.read_u32(node.wrapping_add(off)).unwrap_or(u32::MAX);
    let u64_at = |off: u64| memory.read_u64(node.wrapping_add(off)).unwrap_or(0);
    eprintln!(
        "[node-trace] rip={rip:#x} hits={} teb={:#x} node={node:#x} rdx={:#x} r8={:#x} r9={:#x} pend={} typ={:#x} fn50={:#x} d8={:#x} dep72={} c9={} ca={} cb={} cc={} ce={:#x} f0={:#x} e0={}",
        n + 1,
        cpu.gs_base,
        cpu.get(crate::cpu::Register::Rdx),
        cpu.get(crate::cpu::Register::R8),
        cpu.get(crate::cpu::Register::R9),
        u16_at(0x8),
        u8_at(0xb),
        u64_at(0x50),
        u8_at(0xd8),
        u8_at(0x72),
        u8_at(0xc9),
        u8_at(0xca),
        u8_at(0xcb),
        u8_at(0xcc),
        u16_at(0xce),
        u32_at(0xf0),
        u8_at(0xe0),
    );
}

/// Env watch RIPs merged with the programmatic registry (env wins on a
/// duplicate RIP, keeping its counter), sorted by RIP so the per-block
/// lookup in `execute` is a binary search instead of a linear scan over
/// every watched RIP (the ~90-entry `XENORA_WATCH_RIPS` lists cost one
/// compare per entry per dispatcher block entry when scanned linearly).
fn merged_watch_rips() -> Vec<(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)> {
    let mut merged: Vec<(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)> =
        env_watch_rips().to_vec();
    let registry = WATCH_RIP_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (rip, counter) in registry.iter() {
        if !merged.iter().any(|(r, _)| r == rip) {
            merged.push((*rip, std::sync::Arc::clone(counter)));
        }
    }
    drop(registry);
    merged.sort_by_key(|(rip, _)| *rip);
    merged
}

/// Keep the sorted counters across scheduler slices. A version sampled
/// before taking the registry lock can only cause an extra refresh if a
/// registration races the merge. Sampling afterwards could miss that watch.
#[derive(Default)]
struct WatchRipSnapshot {
    version: Option<u64>,
    entries: Vec<(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)>,
}

impl WatchRipSnapshot {
    #[inline]
    fn current(&mut self) -> &[(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)] {
        let version = watch_rip_registry_version();
        if self.version != Some(version) {
            self.entries = merged_watch_rips();
            self.version = Some(version);
        }
        &self.entries
    }
}

/// Armed-flag snapshot for one `execute` slice, captured once at slice
/// start instead of re-reading an atomic or `OnceLock` at every block
/// entry. Every flag here is process-latched state or a latched env
/// probe: the predicate trace and intro-splash gates are `OnceLock`
/// env reads, and the Bink writeback gate is an env probe latched into
/// an atomic, so none of them can change while a slice runs. The one
/// writer of the Bink atomic besides the probe is the test seam
/// `force_bink_writeback_watch_enabled_for_test`, invoked before the
/// engine runs, so a slice-start capture observes it exactly as the
/// former per-block load did. This mirrors the interpreter, which
/// caches the Bink gate in a field at construction
/// (`Interpreter::bink_watch_enabled` in `cpu.rs`); capturing per slice
/// rather than at engine construction keeps the capture at least as
/// fresh as that precedent. The watch-RIP version load deliberately
/// stays per block entry (see the dispatch loop): a load registering a
/// new watched RIP mid-slice must take effect at the next block entry.
#[derive(Clone, Copy)]
struct BlockEntryHooks {
    predicate_trace: bool,
    bink_writeback_watch: bool,
    /// Opt-in A/B diagnostic (`XENORA_FORCE_FREE_LOCK`), see
    /// [`crate::cpu::force_free_lock_before_block`].
    force_free_lock: bool,
    /// Traced block entries for the four diagnostic hooks below: their
    /// RIPs are OnceLock-latched here once per slice instead of loaded
    /// per block entry on the hottest dispatch loop.
    node_trace: Option<u64>,
    dep_trace: Option<u64>,
    notify_trace: Option<u64>,
    walk_trace: Option<u64>,
    sing_trace: Option<u64>,
}

impl BlockEntryHooks {
    fn entry_enabled(&self) -> bool {
        self.predicate_trace
            || self.bink_writeback_watch
            || self.force_free_lock
            || self.traces_enabled()
    }

    fn step_enabled(&self, range_enabled: bool) -> bool {
        range_enabled || self.predicate_trace || self.bink_writeback_watch
    }

    #[cold]
    #[inline(never)]
    fn before_block(&self, cpu: &CpuState, access: &mut GuestAccess<'_>) {
        // Predicate witness, gated by the slice-captured env latch:
        // with the trace off (the normal case) this costs one local
        // bool test instead of a call plus its RIP range checks.
        if self.predicate_trace {
            phoenix_predicate_witness(cpu, access.read());
        }

        // Bink writeback watch at this block entry, gated by the
        // slice-captured latch. Arms at the writeback entry RIP and
        // snapshots present planes on arrival at the armed return
        // RIP, queueing spans for the scheduler-turn drain — the DBT
        // counterpart of the interpreter step hook.
        if self.bink_writeback_watch {
            crate::cpu::bink_writeback_before_block(cpu, access.read());
        }

        if self.traces_enabled() {
            self.trace(cpu, access.read());
        }

        // Lock-force A/B (`XENORA_FORCE_FREE_LOCK`, see
        // `cpu::force_free_lock_before_block`): a forcing diagnostic,
        // so it takes an exclusive window like the service calls above
        // and is skipped rather than failing the slice when none is
        // available. It writes once, then the latched bool makes it a
        // no-op.
        if self.force_free_lock {
            access.with_exclusive(crate::cpu::force_free_lock_before_block);
        }
    }

    #[cold]
    #[inline(never)]
    fn diagnostic_limit(
        &self,
        cpu: &CpuState,
        access: &GuestAccess<'_>,
        phoenix_xciii: Option<(u64, u64, u64, u64)>,
        block_limit: usize,
    ) -> usize {
        // Limit blocks near the trace range to one instruction; this prevents
        // a fall-through block from passing over its entry unnoticed.
        let block_limit = if let Some((lo, hi, _, lo_expanded)) = phoenix_xciii {
            if (lo_expanded..hi).contains(&cpu.rip) {
                if (lo..hi).contains(&cpu.rip) {
                    phoenix_xciii_record(cpu, access.read());
                }
                1
            } else {
                block_limit
            }
        } else {
            block_limit
        };
        // Predicate witness: single-step the callback acceptance
        // window so its RIPs are observed at block entries. The
        // slice-captured latch short-circuits first, so with the
        // trace off neither the window ranges nor the witness
        // `OnceLock` inside `phoenix_predicate_watch` is touched.
        let block_limit = if self.predicate_trace && phoenix_predicate_watch(cpu.rip) {
            1
        } else {
            block_limit
        };
        // Bink writeback watch: single-step the writeback entry and
        // any armed return RIP. Only full blocks carry link stubs,
        // so these one-instruction blocks can never be link targets
        // a predecessor jumps into unobserved. Gated on the
        // slice-captured latch so a disabled watch skips the probe
        // (entry-VA computation plus thread-local pending scans)
        // entirely; while enabled the probe itself still runs per
        // block entry, because its pending-return arm depends on
        // thread-local state this loop cannot mirror safely.
        if self.bink_writeback_watch && crate::cpu::bink_writeback_single_step(cpu, access.read()) {
            1
        } else {
            block_limit
        }
    }

    fn traces_enabled(&self) -> bool {
        self.node_trace.is_some()
            || self.dep_trace.is_some()
            || self.notify_trace.is_some()
            || self.walk_trace.is_some()
            || self.sing_trace.is_some()
    }

    #[cold]
    fn trace(&self, cpu: &CpuState, memory: &GuestMemory) {
        node_trace_before_block(cpu, memory, self.node_trace);
        dep_trace_before_block(cpu, memory, self.dep_trace);
        notify_trace_before_block(cpu, memory, self.notify_trace);
        walk_trace_before_block(cpu, memory, self.walk_trace);
        sing_trace_before_block(cpu, memory, self.sing_trace);
    }

    fn capture() -> Self {
        Self {
            predicate_trace: phoenix_predicate_trace_enabled(),
            bink_writeback_watch: crate::cpu::bink_writeback_watch_enabled(),
            force_free_lock: crate::cpu::force_free_lock_armed(),
            node_trace: node_trace_rip(),
            dep_trace: dep_trace_rip(),
            notify_trace: notify_trace_rip(),
            walk_trace: walk_trace_rip(),
            sing_trace: sing_trace_rip(),
        }
    }
}

#[cold]
#[inline(never)]
fn record_watched_rips(
    cpu: &CpuState,
    access: &GuestAccess<'_>,
    hits: &[(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)],
) {
    use std::sync::atomic::Ordering::Relaxed;
    for (rip, counter) in hits {
        debug_assert_eq!(cpu.rip, *rip);
        let n = counter.fetch_add(1, Relaxed);
        crate::module_store::note_bink_real_open_hit(*rip);
        if n == 0 || n % 1000 == 999 {
            eprintln!("[watch-rip] rip={rip:#x} hits={}", n + 1);
        }
        if n < watch_rip_regs_cap()
            || watch_rip_rcx_filter() == Some(cpu.get(crate::cpu::Register::Rcx))
            || watch_rip_rsi_filter() == Some(cpu.get(crate::cpu::Register::Rsi))
        {
            eprintln!(
                "[watch-rip-regs] rip={rip:#x} hits={} teb={:#x} rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} rsi={:#x} rdi={:#x} r8={:#x} r9={:#x} rsp={:#x}",
                n + 1,
                cpu.gs_base,
                cpu.get(crate::cpu::Register::Rax),
                cpu.get(crate::cpu::Register::Rbx),
                cpu.get(crate::cpu::Register::Rcx),
                cpu.get(crate::cpu::Register::Rdx),
                cpu.get(crate::cpu::Register::Rsi),
                cpu.get(crate::cpu::Register::Rdi),
                cpu.get(crate::cpu::Register::R8),
                cpu.get(crate::cpu::Register::R9),
                cpu.get(crate::cpu::Register::Rsp),
            );
            if watch_rip_deref_r8() {
                let r8 = cpu.get(crate::cpu::Register::R8);
                let words = [0u64, 8, 16, 24]
                    .map(|off| access.read().read_u64(r8.wrapping_add(off)).unwrap_or(0));
                eprintln!(
                    "[watch-rip-deref] rip={rip:#x} hits={} r8={r8:#x} words=[{:#x},{:#x},{:#x},{:#x}]",
                    n + 1,
                    words[0],
                    words[1],
                    words[2],
                    words[3]
                );
            }
            if std::env::var_os("XENORA_WATCH_RIP_DEREF_RSI").is_some_and(|v| v == "1") {
                let rsi = cpu.get(crate::cpu::Register::Rsi);
                let rsp = cpu.get(crate::cpu::Register::Rsp);
                let rd = |off: u64| access.read().read_u64(rsi.wrapping_add(off)).unwrap_or(0);
                let sd = |off: u64| access.read().read_u64(rsp.wrapping_add(off)).unwrap_or(0);
                eprintln!(
                    "[watch-rip-obj] rip={rip:#x} hits={} rsi={rsi:#x} buf={:#x},{:#x},{:#x} c25a0={:#x} c25a4={:#x} c25a8={:#x} c25ac={:#x} c25b0={:#x} c25b4={:#x} stack88={:#x} stack58={:#x} stack68={:#x} stack70={:#x} stack60={:#x}",
                    n + 1,
                    rd(0x1d0),
                    rd(0x1d8),
                    rd(0x1e0),
                    rd(0x5a0) & 0xffff_ffff,
                    rd(0x5a4) & 0xffff_ffff,
                    rd(0x5a8) & 0xffff_ffff,
                    rd(0x5ac) & 0xffff_ffff,
                    rd(0x5b0) & 0xffff_ffff,
                    rd(0x5b4) & 0xffff_ffff,
                    sd(0x88),
                    sd(0x58),
                    sd(0x68),
                    sd(0x70),
                    sd(0x60)
                );
            }
        }
    }
}

/// Range of entries in the RIP-sorted `watched` list whose RIP equals
/// `rip`; empty (at the insertion point) on a miss. Duplicate watched
/// RIPs stay contiguous under the stable sort, so every duplicate
/// counter keeps the increment the former linear scan gave it.
fn watched_rip_range(
    watched: &[(u64, std::sync::Arc<std::sync::atomic::AtomicU64>)],
    rip: u64,
) -> (usize, usize) {
    // Module watches cluster in a narrow address range. Reject unrelated
    // blocks before searching the current sorted snapshot.
    let Some((first, rest)) = watched.split_first() else {
        return (0, 0);
    };
    if rip < first.0 {
        return (0, 0);
    }
    if rip > rest.last().unwrap_or(first).0 {
        return (watched.len(), watched.len());
    }
    let start = watched.partition_point(|(r, _)| *r < rip);
    let mut end = start;
    while end < watched.len() && watched[end].0 == rip {
        end += 1;
    }
    (start, end)
}

#[cfg(test)]
mod watch_rip_range_tests {
    use super::{BlockEntryHooks, merged_watch_rips, parse_watch_hex_text, watched_rip_range};
    use std::sync::{Arc, atomic::AtomicU64};

    #[test]
    fn diagnostic_gates_keep_single_stepping_separate_from_entry_traces() {
        let off = BlockEntryHooks {
            predicate_trace: false,
            bink_writeback_watch: false,
            force_free_lock: false,
            node_trace: None,
            dep_trace: None,
            notify_trace: None,
            walk_trace: None,
            sing_trace: None,
        };
        assert!(!off.entry_enabled());
        assert!(!off.step_enabled(false));
        assert!(off.step_enabled(true));
        for hooks in [
            BlockEntryHooks {
                predicate_trace: true,
                ..off
            },
            BlockEntryHooks {
                bink_writeback_watch: true,
                ..off
            },
        ] {
            assert!(hooks.entry_enabled());
            assert!(hooks.step_enabled(false));
        }
        for hooks in [
            BlockEntryHooks {
                force_free_lock: true,
                ..off
            },
            BlockEntryHooks {
                sing_trace: Some(0),
                ..off
            },
        ] {
            assert!(hooks.entry_enabled());
            assert!(!hooks.step_enabled(false));
        }
    }

    fn sorted_watch(rips: &[u64]) -> Vec<(u64, Arc<AtomicU64>)> {
        rips.iter()
            .map(|rip| (*rip, Arc::new(AtomicU64::new(0))))
            .collect()
    }

    #[test]
    fn watch_rip_range_finds_hit_miss_and_duplicates() {
        let watched = sorted_watch(&[0x1000, 0x2000, 0x2000, 0x4000]);
        // Hit, including both duplicate counters for 0x2000.
        let (lo, hi) = watched_rip_range(&watched, 0x2000);
        assert_eq!((lo, hi), (1, 3));
        for (dup, _) in &watched[lo..hi] {
            assert_eq!(*dup, 0x2000);
        }
        // Misses below, between, and above entries give an empty range
        // at the insertion point.
        for miss in [0, 0x1500, 0x3000, 0x5000] {
            let (lo, hi) = watched_rip_range(&watched, miss);
            assert_eq!(lo, hi, "miss {miss:#x} must be an empty range");
            assert!(watched[..lo].iter().all(|(r, _)| *r < miss));
            assert!(watched[lo..].iter().all(|(r, _)| *r > miss));
        }
        assert_eq!(watched_rip_range(&[], 0x1000), (0, 0));
    }

    #[test]
    fn watch_snapshot_refresh_preserves_existing_counters() {
        let mut snapshot = super::WatchRipSnapshot::default();
        let _ = snapshot.current();
        let first = 0xdead_0000_abc0_0001;
        super::register_watch_rip(first);
        let entries = snapshot.current();
        let old = Arc::clone(&entries[watched_rip_range(entries, first).0].1);
        let second = first + 1;
        super::register_watch_rip(second);
        let entries = snapshot.current();
        let (lo, hi) = watched_rip_range(entries, second);
        assert!(lo < hi);
        assert!(Arc::ptr_eq(
            &old,
            &entries[watched_rip_range(entries, first).0].1
        ));
    }

    #[test]
    fn watch_hex_text_parses_filter_values() {
        // The RSI filter isolates the eb0-hash apply hit; a parse
        // regression here silently loses that discriminator.
        assert_eq!(parse_watch_hex_text("0x8512cc92"), Some(0x8512cc92));
        assert_eq!(parse_watch_hex_text("8512CC92"), Some(0x8512cc92));
        assert_eq!(parse_watch_hex_text(" 0x1c086766a0 "), Some(0x1c086766a0));
        assert_eq!(parse_watch_hex_text(""), None);
        assert_eq!(parse_watch_hex_text("0xzz"), None);
    }

    #[test]
    fn merged_watch_rips_is_sorted_by_rip() {
        let merged = merged_watch_rips();
        assert!(
            merged.windows(2).all(|w| w[0].0 <= w[1].0),
            "merged watch snapshot must stay RIP-sorted for binary search"
        );
        // Every merged RIP is findable through the sorted snapshot.
        for (rip, _) in &merged {
            let (lo, hi) = watched_rip_range(&merged, *rip);
            assert!(lo < hi && merged[lo].0 == *rip);
        }
    }
}

#[cfg(test)]
mod bink_real_open_hook_tests {
    use super::DbtEngine;
    use crate::cpu::{CpuState, ExitReason};
    use crate::memory::{GuestMemory, MemoryPermissions};

    /// The watch loop calls [`crate::module_store::note_bink_real_open_hit`]
    /// on a hit, not just on a direct call from a test: executing a guest
    /// block at a registered real `BinkOpen` RIP raises the mirrored
    /// real-path counter. The module-store tests call the mirror
    /// directly, so without this test the DBT hook could stop calling it
    /// and every test would still pass.
    #[test]
    fn dbt_watch_hit_reaches_bink_real_open_mirror() {
        // The watch registry and the mirrored counter are process-global;
        // serialize against the other delta-asserting test.
        let _guard = crate::module_store::BINK_HITS_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A base no other test uses.
        const BASE: u64 = 0xb180_0000;
        const ENTRY_RVA: u32 = 0x1000;
        let entry = BASE + u64::from(ENTRY_RVA);
        crate::module_store::register_bink_open_watch_rips(BASE, &[ENTRY_RVA]);
        assert!(crate::module_store::bink_real_open_watch_rip_registered(
            entry
        ));
        // `mov eax, 0x2a; hlt`
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                entry,
                6,
                MemoryPermissions::READ_EXECUTE,
                &[0xB8, 0x2a, 0, 0, 0, 0xF4],
            )
            .unwrap();
        let mut cpu = CpuState::new(entry, 0);
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        let before = crate::module_store::bink_real_open_hits();
        let result = engine.run(&mut cpu, &mut memory, 4);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(
            crate::module_store::bink_real_open_hits(),
            before + 1,
            "the DBT watch loop must report the real BinkOpen entry through the mirror"
        );
    }
}

/// MXCSR bits that change SSE arithmetic results: DAZ (bit 6), RC (13-14)
/// and FTZ (15). All clear is the reset state (round-to-nearest, denormals
/// preserved), which is also the host FPCR state native blocks assume.
const MXCSR_DAZ: u32 = 1 << 6;
const MXCSR_RC_MASK: u32 = 0b11 << 13;
const MXCSR_FTZ: u32 = 1 << 15;

/// Map guest MXCSR onto the host AArch64 FPCR for one native block call
/// (MetalWatch Playbook v3.7 erratum `err-apple7-10-ftz-subnormal`, limit
/// `lim-fp32-denorm-inf-nan`: M1-M5 have no full FP32 denormal parity, so a
/// guest that enables flush-to-zero/denormals-as-zero or a non-nearest
/// rounding mode after the opening scene must not silently run under the
/// host's round-to-nearest, denormal-preserving FPCR). FTZ and DAZ both
/// map to FPCR.FZ (bit 24) — AArch64 has no separate DAZ bit, the same
/// folding QEMU uses. RC maps to FPCR.RMode (bits 23-22) with the directed
/// modes swapped (x86: 01=-inf, 10=+inf; ARM: 01=+inf, 10=-inf). DN
/// (bit 25) is cleared so NaN payloads propagate as x86 does instead of
/// collapsing to the default NaN. Every other host FPCR bit (exception
/// enables, AHP) is preserved. Pure and host-FPCR based: the caller saves
/// the host FPCR before the block and restores it after, so guest FP
/// state never leaks into host Rust executed between blocks.
fn guest_fpcr(mxcsr: u32, host_fpcr: u64) -> u64 {
    const FPCR_RMODE: u64 = 0b11 << 22;
    const FPCR_FZ: u64 = 1 << 24;
    const FPCR_DN: u64 = 1 << 25;
    let rc = (mxcsr & MXCSR_RC_MASK) >> 13;
    // Swap the low two bits: 00 and 11 are already identical in both encodings.
    let rmode = u64::from(((rc & 1) << 1) | (rc >> 1));
    let fz = u64::from(mxcsr & (MXCSR_FTZ | MXCSR_DAZ) != 0);
    (host_fpcr & !(FPCR_RMODE | FPCR_FZ | FPCR_DN)) | (rmode << 22) | (fz << 24)
}

#[cfg(target_arch = "aarch64")]
fn host_fpcr() -> u64 {
    let value: u64;
    // SAFETY: FPCR is EL0-accessible; a plain read has no side effects.
    unsafe {
        std::arch::asm!("mrs {}, fpcr", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

#[cfg(not(target_arch = "aarch64"))]
fn host_fpcr() -> u64 {
    0
}

#[cfg(target_arch = "aarch64")]
fn set_host_fpcr(value: u64) {
    // SAFETY: FPCR is EL0-accessible. Callers always restore the saved host
    // value after the native block returns.
    unsafe {
        std::arch::asm!("msr fpcr, {}", in(reg) value, options(nomem, nostack, preserves_flags));
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn set_host_fpcr(_value: u64) {}

#[cfg(test)]
mod mxcsr_fpcr_tests {
    use super::{MXCSR_DAZ, MXCSR_FTZ, guest_fpcr};

    #[test]
    fn guest_fpcr_maps_ftz_daz_and_rounding() {
        let host = (1 << 25) | (0b11 << 8); // DN set plus unrelated bits
        // FTZ|DAZ|round-toward-+inf (x86 RC=10) -> FZ=1, RMODE=01, DN=0.
        let mapped = guest_fpcr(MXCSR_FTZ | MXCSR_DAZ | (0b10 << 13), host);
        assert_eq!(mapped & (0b11 << 22), 0b01 << 22);
        assert_eq!(mapped & (1 << 24), 1 << 24);
        assert_eq!(mapped & (1 << 25), 0);
        assert_eq!(mapped & (0b11 << 8), 0b11 << 8, "host bits preserved");
        // Round-toward--inf (x86 RC=01) -> RMODE=10; reset MXCSR -> RN, no FZ.
        assert_eq!(guest_fpcr(0b01 << 13, 0) & (0b11 << 22), 0b10 << 22);
        assert_eq!(guest_fpcr(0x1F80, (1 << 24) | (0b11 << 22)), 0);
    }
}

#[cfg(test)]
mod link_publication_tests {
    use super::{DbtEngine, LinkTarget, RETIRED_EPOCH, SharedLinkArena};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The stub in `emit_link_exit` samples a slot target, then the
    /// target's epoch, then its body. Publication must never pair a live
    /// epoch with a body from another publication: the stub would branch
    /// into code the dispatcher did not verify for that epoch. Every
    /// publication here uses a unique epoch and a body derived from it,
    /// so a pair is consistent exactly when the body matches the epoch.
    #[test]
    fn a_live_epoch_is_never_paired_with_another_publication_s_body() {
        let arena = SharedLinkArena::new();
        let links = arena.allocate(0x1000, false);
        // SAFETY: the record is owned by `arena`, which outlives the writer
        // thread (joined below).
        let target = unsafe { std::ptr::addr_of_mut!((*links).target) };
        fn body_for(epoch: u64) -> u64 {
            epoch * 0x1000 + 0xabc
        }
        DbtEngine::publish_link_target(target, body_for(1), 1);
        let writer_done = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&writer_done);
        let target_addr = target as usize;
        let writer = std::thread::spawn(move || {
            let target = target_addr as *mut LinkTarget;
            for epoch in 2..200_000u64 {
                DbtEngine::publish_link_target(target, body_for(epoch), epoch);
            }
            done.store(true, Ordering::Release);
        });
        let mut consistent = 0u64;
        while !writer_done.load(Ordering::Acquire) {
            let first = DbtEngine::load_link_epoch(target);
            if first == RETIRED_EPOCH {
                continue;
            }
            let body = DbtEngine::load_link_word(DbtEngine::link_body_word(target));
            let second = DbtEngine::load_link_epoch(target);
            // Only a sample whose epoch did not change across the body read
            // can be judged: epochs are unique, so an unchanged epoch means
            // no publication completed in between.
            if first == second {
                assert_eq!(
                    body,
                    body_for(first),
                    "live epoch {first} paired with body {body:#x}"
                );
                consistent += 1;
            }
        }
        writer.join().unwrap();
        assert!(consistent > 0, "reader never sampled a stable live epoch");
    }
}

#[cfg(test)]
mod shared_reclamation_tests {
    use super::*;
    use crate::dbt_pressure::{CachePressure, Pressure, PressureSample};
    use crate::memory::{GuestMemory, MemoryPermissions};
    use std::time::Instant;

    const CODE: u64 = 0x1000;

    /// One translated block on an engine that has both reclamation paths
    /// armed, so a missing guard would actually discard the arena.
    fn engine_with_translation() -> DbtEngine {
        let code = [0xB8, 0x01, 0x00, 0x00, 0x00, 0xF4]; // mov eax, 1; hlt
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(CODE, code.len(), MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        engine.set_jit_recycling(true);
        let mut cpu = CpuState::new(CODE, 0);
        // A full block budget keeps the translation in the main block cache.
        let result = engine.run(&mut cpu, &mut memory, MAX_BLOCK_INSTRUCTIONS);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        // A pressure policy is installed only after the run, so the run
        // itself never samples the real host pressure.
        engine.cache_pressure = Some(CachePressure::new(PressureSample::default()));
        assert!(engine.recycle_jit_on_exhaustion);
        assert!(engine.cache_pressure.is_some());
        assert!(engine.jit.used() > 0);
        engine
    }

    /// Creating a sibling must disable reclamation on the parent as well,
    /// and a later configuration call must not re-enable it: the shared
    /// arena cannot be discarded while the family exists.
    #[test]
    fn minting_a_sibling_disables_reclamation_structurally() {
        let mut engine = engine_with_translation();
        let _sibling = engine.sibling();
        assert!(!engine.recycle_jit_on_exhaustion);
        assert!(engine.cache_pressure.is_none());
        engine.set_jit_recycling(true);
        assert!(
            !engine.recycle_jit_on_exhaustion,
            "reclamation was re-enabled after the family existed"
        );
        let used = engine.jit.used();
        engine.recycle_jit();
        assert_eq!(engine.jit_recycles(), 0);
        assert_eq!(engine.jit.used(), used);
        assert!(!engine.block_cache.is_empty());
    }

    /// A pressure policy installed after the family exists must not retire
    /// the shared arena even when it requests reclamation: the guard is in
    /// the path, not in the caller's convention.
    #[test]
    fn host_pressure_never_discards_a_sibling_family_arena() {
        let mut engine = engine_with_translation();
        let _sibling = engine.sibling();
        let initial = PressureSample::default();
        engine.cache_pressure = Some(CachePressure::new(initial));
        let warning = initial.record(Pressure::Warning);
        let now = Instant::now();
        let used = engine.jit.used();
        // Non-null so a missing guard would also take the retire path.
        let mut missed = 0x1000 as *mut LinkSlot;
        engine.apply_cache_pressure(warning, || now, &mut missed);
        assert_eq!(engine.jit_recycles(), 0);
        assert_eq!(engine.jit.used(), used);
        assert!(!engine.block_cache.is_empty());
        assert!(!engine.pressure_retires_pending_link);
        assert_eq!(missed, 0x1000 as *mut LinkSlot);
    }

    /// A sibling must see the same persistent translation cache as the
    /// engine that attached it: per-engine copies meant only the main
    /// engine ever consulted the on-disk cache.
    #[test]
    fn sibling_shares_the_persistent_translation_cache() {
        use crate::dbt_cache::{CacheLimits, PersistentTranslationCache, default_identity};
        let mut engine = engine_with_translation();
        let root = std::env::temp_dir().join(format!(
            "xenora-sibling-cache-{}",
            std::process::id()
        ));
        let code = [0xB8, 0x01, 0x00, 0x00, 0x00, 0xF4]; // mov eax, 1; hlt
        let identity = default_identity(&code);
        engine.attach_persistent_cache(
            PersistentTranslationCache::open(&root, CacheLimits::default()).unwrap(),
            identity.clone(),
        );
        let mut sibling = engine.sibling();
        let parent = engine.persistent_cache.as_ref().unwrap();
        let child = sibling.persistent_cache.as_ref().unwrap();
        assert!(
            std::sync::Arc::ptr_eq(parent, child),
            "the family must share one cache store"
        );
        assert_eq!(sibling.cache_identity.as_ref(), Some(&identity));
        // Detaching on one engine must not blind the other.
        sibling.detach_persistent_cache();
        assert!(engine.persistent_cache.is_some());
        assert!(engine.cache_identity.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod select_block_hit_timing {
    use super::{DbtEngine, MAX_BLOCK_INSTRUCTIONS};
    use crate::memory::{GuestMemory, MemoryPermissions};

    /// Opt-in timing for the fresh-epoch `select_block` hit path (hash
    /// probe, LRU restamp, epoch check, hit counters and the
    /// link-target epoch store), cycling 64 translated blocks so no
    /// single slot stays L1-resident by repetition. Every sample is
    /// checked against the warm-up selections' code pointers. Run in
    /// release on an idle host:
    ///
    /// ```text
    /// cargo test --release -p xenora-loader --lib select_block_fresh_hit_timing -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "manual select_block hit-path timing run; release build on an otherwise idle host"]
    fn select_block_fresh_hit_timing() {
        time_selection(false);
    }

    #[test]
    #[ignore = "manual select_block verification timing; use a release build"]
    fn select_block_verified_hit_timing() {
        time_selection(true);
    }

    fn time_selection(reverify: bool) {
        use std::hint::black_box;
        use std::time::Instant;

        const BLOCKS: u64 = 64;
        const BASE: u64 = 0x10000;
        let mut memory = GuestMemory::new();
        for index in 0..BLOCKS {
            // mov eax, imm32; hlt
            let mut code = vec![0xB8];
            code.extend_from_slice(&(index as u32).to_le_bytes());
            code.push(0xF4);
            memory
                .map_region_with_data(
                    BASE + index * 0x1000,
                    code.len(),
                    MemoryPermissions::READ_EXECUTE,
                    &code,
                )
                .unwrap();
        }
        let mut engine = DbtEngine::new(1024 * 1024).unwrap();
        engine.advance_epoch();
        let mut codes = Vec::with_capacity(BLOCKS as usize);
        for index in 0..BLOCKS {
            let selected = engine
                .select_block(BASE + index * 0x1000, &memory, MAX_BLOCK_INSTRUCTIONS)
                .unwrap();
            codes.push(selected.code as u64);
        }
        let accesses = 65_536usize;
        let mask = (BLOCKS - 1) as usize;
        let expected: u64 = (0..accesses).map(|step| codes[step & mask]).sum();
        let mut timings = Vec::with_capacity(9);
        for sample in 0..11 {
            let before = engine.profile.verified_cache_bytes;
            let started = Instant::now();
            let mut sum = 0u64;
            for step in 0..accesses {
                if reverify && step & mask == 0 {
                    engine.advance_epoch();
                }
                let rip = black_box(BASE + (step as u64 & mask as u64) * 0x1000);
                let selected = engine
                    .select_block(rip, &memory, MAX_BLOCK_INSTRUCTIONS)
                    .unwrap();
                sum += selected.code as u64;
            }
            let elapsed = started.elapsed();
            assert_eq!(sum, expected, "sample {sample}");
            assert_eq!(
                engine.profile.verified_cache_bytes - before,
                if reverify { accesses as u64 * 6 } else { 0 }
            );
            if sample >= 2 {
                timings.push(elapsed.as_nanos() as f64 / accesses as f64);
            }
        }
        timings.sort_by(f64::total_cmp);
        let kind = if reverify { "verified" } else { "fresh" };
        println!(
            "select-block-{kind}-hit blocks={BLOCKS} accesses={accesses} samples=9 median_ns_per_select={:.3} timings={timings:?}",
            timings[timings.len() / 2]
        );
    }
}

/// Code pages of every translation cached by one engine family, shared by
/// all its per-guest-thread engines.
///
/// The block cache, code arena and link arena are shared, so an engine can
/// execute a block translated by a sibling without ever translating it
/// itself. Store detection (`note_store`) must therefore ask about the
/// family's pages, not only the pages this engine happened to translate.
/// `version` is bumped (release) after every inserted run and sampled
/// (acquire) by each engine at block entry; the mutex guard supplies the
/// actual happens-before for the runs themselves.
struct FamilyCodePages {
    pages: std::sync::Mutex<CodePages>,
    /// Starts at 1 so a sibling's zero-initialized mirror always refreshes
    /// on its first block entry.
    version: std::sync::atomic::AtomicU64,
}

impl FamilyCodePages {
    fn record(&self, start: u64, len: u64) {
        if len == 0 {
            return;
        }
        let mut pages = self
            .pages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pages.insert(start, len) {
            self.version
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Dynamic Binary Translator and native execution runtime.
///
/// # Direct block linking
///
/// A full block whose last instruction has static successors (the next
/// instruction after a block that ends at the instruction quota, the target
/// of a relative `JMP` or `CALL`, both sides of a `Jcc`) ends with an exit
/// stub. Native returns also have a stub for their last destination.
/// The stub may jump straight to the translated block of that successor
/// instead of returning to the dispatcher. Links are words in host data
/// memory, read by the stub. By default emitted code is never rewritten.
/// The opt-in native-publication constructor reserves a NOP for each static
/// successor before the indirect jump. It can publish a direct branch
/// only at dispatcher boundaries, after all the same runtime guards.
///
/// The stub follows a link only when all of these hold:
///
/// - the target block starts at the guest address control reaches (checked
///   at installation for static edges and against the popped RIP on every
///   return);
/// - in the current verification epoch, the dispatcher selected that block
///   for its address after its trampoline and service checks, and either
///   translated it or found its guest bytes unchanged;
/// - after this block, enough of the budget is left that the dispatcher would
///   also select a full block: [`MAX_BLOCK_INSTRUCTIONS`] for [`Self::run`],
///   one instruction for a slice;
/// - nothing in the chain recorded an exit or a fault, stored into a guest
///   page that holds bytes some cached block was translated from, or ran an
///   instruction through the shared semantics, which may write anywhere.
///
/// The epoch advances at the start of every run, since the host may change
/// guest memory or pass another address space between runs, and within a run
/// after every service call, trampoline dispatch and fault dispatch, and after
/// any block that ended a chain for one of the reasons in the last point. A
/// block translated again because its bytes changed has its link target
/// retired for good. Every other transition goes through the dispatcher, which
/// keeps its lookup. A cached block records the epoch it was last verified
/// in (at translation, or by a dispatcher byte comparison); while that epoch
/// is still current no writer has touched guest code since — every store
/// into a code page, shared-semantics instruction, service call, fault and
/// run boundary advances the epoch first — so the dispatcher accepts the
/// block without re-comparing its source bytes, the same proof a followed
/// link relies on. Only a stale-epoch hit pays the byte comparison.
pub struct DbtEngine {
    /// The code pages of every translation in the family's shared block
    /// caches, when this engine has siblings. Store detection is a safety
    /// property of the *shared* cache: an engine may execute a block it
    /// never translated, and a store from this engine must still end the
    /// chain when it touches that block's page. A lone engine owns its
    /// `code_pages` outright and never pays the version check.
    family_code_pages: Option<std::sync::Arc<FamilyCodePages>>,
    /// The `FamilyCodePages::version` the local `code_pages` snapshot
    /// mirrors; refreshed at block entry when a sibling registered a page.
    code_pages_version: u64,
    jit: SharedCodeArena,
    recycle_jit_on_exhaustion: bool,
    jit_recycles: u64,
    cache_pressure: Option<CachePressure>,
    watch_rips: WatchRipSnapshot,
    report_memory: bool,
    integer_regions: bool,
    #[cfg(test)]
    simulated_pressure: std::collections::VecDeque<(PressureSample, Instant)>,
    #[cfg(test)]
    pressure_polls: usize,
    #[cfg(test)]
    pressure_retires_pending_link: bool,
    // Open-addressing FxHash maps (see `BlockCacheMap` in
    // `dbt_parts/cache.rs`): the dispatcher probes these on every block
    // entry, so the key hash is one multiply-shift instead of SipHash.
    block_cache: SharedBlockCache<u64, CachedBlock>,
    selection_hints: SelectionHints,
    limited_block_cache: SharedBlockCache<(u64, usize), CachedBlock>,
    /// Monotonic dispatcher access counter stamped into cached blocks for
    /// approximate-LRU compaction victim choice.
    cache_access_stamp: u64,
    assembler: Arm64Assembler,
    /// Scratch for fault-patch positions while a block is emitted. Its length
    /// is always zero between translations; keeping only the capacity avoids
    /// one vector allocation per cold block.
    fault_guard_scratch: Vec<usize>,
    /// Reused during cold decoding. Emitted code cannot borrow this storage.
    decode_scratch: Vec<Insn>,
    links: SharedLinkArena,
    /// Current verification epoch; see the type documentation.
    epoch: u64,
    /// The counter `epoch` is drawn from. An engine with no siblings owns
    /// a private counter; `sibling` hands every per-guest-thread engine the
    /// same one, so an epoch number never means different verification
    /// states in two engines sharing a block cache. A cached block's
    /// `verified_epoch` (and a link target's) is stamped by whichever
    /// engine verified it last; with private counters those numbers would
    /// collide by coincidence and one engine would trust another's
    /// verification of stale code.
    epoch_source: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Whether this engine has a sibling (set for every engine of a
    /// shared family at the first `sibling` call). Gates the per-block
    /// shared-epoch observation, so a lone engine never pays it.
    epoch_shared: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Guest addresses that every cached block was translated from lie in
    /// `code_start..code_end`. Empty while nothing is cached.
    code_start: u64,
    code_end: u64,
    /// The guest pages those bytes lie in. The hull above can span unrelated
    /// data, such as a stack mapped between two code regions; a store ends a
    /// chain only when it is inside the hull and touches one of these pages.
    code_pages: CodePages,
    /// Caller's direct-linking preference. Optional hot-block profiling
    /// overrides it temporarily so every block reaches the dispatcher.
    linking: bool,
    native_branch_publication: bool,
    native_branch_publications: usize,
    hot_profiler: HotBlockProfiler,
    services: HashMap<u64, HostServiceFn>,
    /// The guest import registry. Shared by reference: sibling engines
    /// dispatch the same services, and the registry owns per-registry
    /// module state that must not be duplicated per engine.
    pub import_registry: Option<std::sync::Arc<crate::imports::ImportRegistry>>,
    pub metrics: DbtMetrics,
    /// Cumulative per-class fallback counts (see `fallback_class` in
    /// `dbt_parts/runtime.rs`). Only accumulated while the
    /// `XENORA_DBT_FALLBACK_HIST` latch is enabled; kept beside `metrics`
    /// rather than inside `DbtMetrics`, which other tools construct
    /// field by field.
    fallback_histogram: [u64; FALLBACK_HISTOGRAM_CLASSES],
    pub link_metrics: LinkMetrics,
    pub profile: DbtProfile,
    /// Whether the timing counters are collected. Disabled by default: the
    /// counters are diagnostic and must not tax normal guest execution.
    profiling: bool,
    /// Exit status of a guest that ended its process on this engine.
    exited: Option<u32>,
    /// Optional on-disk translations. Only blocks the emitter proved portable
    /// are stored, and every restored block is verified before publication.
    /// Shared (`Arc`) with every sibling engine: the cache is one
    /// internally synchronized store for the whole process, and a per-engine
    /// copy meant only the main engine ever consulted it.
    persistent_cache: Option<Arc<PersistentTranslationCache>>,
    hybrid: Option<Box<hybrid::Hybrid>>,
    cache_identity: Option<CacheIdentity>,
    last_persistent_cache_error: Option<String>,
}

impl DbtEngine {
    /// Create a new DBT engine with specified JIT cache capacity (e.g. 1MB).
    pub fn new(capacity: usize) -> Result<Self, JitError> {
        Ok(Self::with_parts(
            SharedCodeArena::new(capacity)?,
            SharedLinkArena::new(),
            SharedBlockCache::new(),
            SharedBlockCache::new(),
        ))
    }

    /// A per-guest-thread engine over this engine's shared code arena,
    /// link arena and block caches, for the concurrent executor
    /// (`XENORA_THREADS=concurrent`): it sees translations and links
    /// published by its siblings, and every engine of the family draws its
    /// verification epoch from one shared counter so a cached block's
    /// epoch stamp is meaningful across engines.
    ///
    /// Configuration a guest thread can observe is copied: host services
    /// and the import registry are shared by reference, and the linking
    /// preferences, memory reporting and profiling flag match the
    /// original. The persistent translation cache, host-pressure observer,
    /// hot-block profiler and metrics stay per engine; the sibling starts
    /// with a fresh watch snapshot (the RIP registry itself is global).
    ///
    /// Minting a sibling is also the point where the family stops being able
    /// to reclaim its shared code arena: both reclamation paths discard code
    /// that siblings may still point into, so this method disables them on
    /// the parent as well as leaving them off on the new engine. The guard
    /// lives in the reclamation paths themselves (see `family_shared`), so a
    /// later `set_jit_recycling(true)` or a fresh pressure observer cannot
    /// re-enable them by accident.
    pub(crate) fn sibling(&mut self) -> Self {
        use std::sync::atomic::Ordering;
        self.epoch_shared.store(true, Ordering::Relaxed);
        self.disable_shared_jit_reclamation();
        // A lone engine advances its epoch locally without touching the
        // shared counter (see `advance_epoch`). Publish that epoch before
        // handing out a sibling: the sibling adopts the counter, and it
        // must never mint an epoch number this engine has already verified
        // blocks under.
        self.epoch_source.fetch_max(self.epoch, Ordering::AcqRel);
        // Store detection follows the shared caches: a sibling may execute a
        // block this engine translated, so both must see the same code
        // pages. The first sibling seeds the family from the parent's pages
        // and the parent joins it, so later translations from either side
        // reach every engine at its next block entry.
        let family = match &self.family_code_pages {
            Some(family) => std::sync::Arc::clone(family),
            None => {
                let family = std::sync::Arc::new(FamilyCodePages {
                    pages: std::sync::Mutex::new(CodePages {
                        runs: self.code_pages.runs.clone(),
                    }),
                    version: std::sync::atomic::AtomicU64::new(1),
                });
                self.family_code_pages = Some(std::sync::Arc::clone(&family));
                family
            }
        };
        let mut sibling = Self::with_parts(
            self.jit.clone(),
            self.links.clone(),
            self.block_cache.clone(),
            self.limited_block_cache.clone(),
        );
        sibling.epoch_source = std::sync::Arc::clone(&self.epoch_source);
        sibling.epoch_shared = std::sync::Arc::clone(&self.epoch_shared);
        sibling.family_code_pages = Some(family);
        sibling.services = self.services.clone();
        sibling.import_registry = self.import_registry.clone();
        // The persistent translation cache is one synchronized store for the
        // process: every engine of the family must be able to consult it, or
        // per-thread engines re-translate what the main engine already has
        // on disk. Only the last error latch stays per engine.
        sibling.persistent_cache = self.persistent_cache.clone();
        sibling.cache_identity = self.cache_identity.clone();
        sibling.linking = self.linking;
        sibling.native_branch_publication = self.native_branch_publication;
        sibling.report_memory = self.report_memory;
        sibling.profiling = self.profiling;
        sibling
    }

    /// Prepare this engine to lead a family of per-guest-thread engines:
    /// disable the two JIT-reclamation paths (cache-exhaustion recycling
    /// and host-pressure retirement) that discard the shared code arena.
    /// A sibling may hold cached blocks and link targets into that arena
    /// across the discard, and nothing rewrites those references, so the
    /// family must never reclaim while it exists. The capacity is the
    /// hosted multi-GiB arena; exhaustion is reported instead of recycled.
    pub(crate) fn disable_shared_jit_reclamation(&mut self) {
        self.recycle_jit_on_exhaustion = false;
        self.cache_pressure = None;
    }

    fn with_parts(
        jit: SharedCodeArena,
        links: SharedLinkArena,
        block_cache: SharedBlockCache<u64, CachedBlock>,
        limited_block_cache: SharedBlockCache<(u64, usize), CachedBlock>,
    ) -> Self {
        Self {
            jit,
            recycle_jit_on_exhaustion: false,
            jit_recycles: 0,
            cache_pressure: None,
            watch_rips: WatchRipSnapshot::default(),
            report_memory: false,
            integer_regions: std::env::var_os("XENORA_DBT_INTEGER_REGIONS")
                .is_some_and(|value| value == "1"),
            #[cfg(test)]
            simulated_pressure: std::collections::VecDeque::new(),
            #[cfg(test)]
            pressure_polls: 0,
            #[cfg(test)]
            pressure_retires_pending_link: false,
            block_cache,
            selection_hints: SelectionHints::default(),
            limited_block_cache,
            cache_access_stamp: 0,
            assembler: Arm64Assembler::new(),
            fault_guard_scratch: Vec::new(),
            decode_scratch: Vec::new(),
            links,
            epoch: RETIRED_EPOCH,
            epoch_source: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            epoch_shared: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            code_start: u64::MAX,
            code_end: 0,
            code_pages: CodePages::default(),
            family_code_pages: None,
            code_pages_version: 0,
            linking: true,
            native_branch_publication: false,
            native_branch_publications: 0,
            hot_profiler: HotBlockProfiler::default(),
            services: HashMap::new(),
            import_registry: None,
            metrics: DbtMetrics::default(),
            fallback_histogram: [0; FALLBACK_HISTOGRAM_CLASSES],
            link_metrics: LinkMetrics::default(),
            profile: DbtProfile::default(),
            profiling: false,
            exited: None,
            persistent_cache: None,
            hybrid: None,
            cache_identity: None,
            last_persistent_cache_error: None,
        }
    }

    /// Hosted PE execution uses a bounded cache that can be recycled at dispatcher boundaries.
    pub(crate) fn new_hosted() -> Result<Self, JitError> {
        let host_ram = hosted_ram_bytes();
        let profile = std::env::var_os("XENORA_MEMORY_PROFILE");
        let profile = MemoryProfile::parse(profile.as_deref())?;
        let override_mib = std::env::var_os("XENORA_JIT_CACHE_MIB");
        let capacity = profiled_jit_capacity(
            profile,
            host_ram,
            override_mib.as_deref().and_then(std::ffi::OsStr::to_str),
        );
        // The concurrent executor runs one DBT engine per guest thread over
        // one shared code arena and never reclaims it (see
        // `disable_shared_jit_reclamation`), so the family needs the
        // full mapping from the start. Stage publication under the arena
        // mutex so siblings can grow into the second half without remapping.
        //
        // The 1 GiB family floor replaced a 256 MiB one after a long title
        // run exhausted it (`JitCacheExhausted`) at ~5.1B steps. For scale,
        // the reference native runtime ahead-of-time lifts the same title
        // into about 3 GiB of translated code, so even 1 GiB is a small
        // fraction of what the guest's code actually needs.
        let mut engine = if crate::scheduler::concurrent_execution() {
            let mut engine = Self::new(1024 * JIT_MIB)?;
            engine.jit.stage_publication(512 * JIT_MIB);
            engine
        } else {
            Self::new(capacity)?
        };
        if let Some(path) = std::env::var_os("XENORA_DBT_HOT_PROFILE")
            && !path.is_empty()
        {
            engine.hybrid = hybrid::Hybrid::start(path.into(), engine.integer_regions)
                .map_err(|error| eprintln!("DBT hot profile unavailable: {error}"))
                .ok();
        }
        engine.set_jit_recycling(true);
        engine.report_memory = memory_ledger::is_active();
        if watch_host_pressure() {
            engine.cache_pressure = Some(CachePressure::new(current_pressure()));
        }
        if engine.report_memory {
            memory_ledger::record_hosted_jit_policy(
                profile,
                host_ram,
                override_mib.as_deref(),
                engine.jit.capacity(),
                engine.cache_pressure.is_some(),
            );
        }
        if std::env::var_os("XENORA_JIT_TRACE").is_some() {
            let observer = if engine.cache_pressure.is_some() {
                "initialized"
            } else {
                "unavailable"
            };
            eprintln!(
                "[jit-cache] capacity_bytes={} recycling=enabled memory_profile={profile:?} host_ram_bytes={host_ram:?} pressure_observer={observer}",
                engine.jit.capacity(),
            );
        }
        Ok(engine)
    }

    /// Opt in to bounded retries after native-code cache exhaustion: first
    /// a compaction that evicts the coldest quarter of cached blocks and
    /// replays the survivors (see `compact_jit_cache_on_exhaustion`), then,
    /// only if the pending block still does not fit, a full recycle.
    /// Re-enabling is refused once the engine belongs to a family: the
    /// shared code arena may not be recycled while siblings can point into
    /// it (see [`Self::family_shared`]).
    pub fn set_jit_recycling(&mut self, enabled: bool) {
        self.recycle_jit_on_exhaustion = enabled && !self.family_shared();
    }

    pub fn jit_recycles(&self) -> u64 {
        self.jit_recycles
    }

    /// Whether this engine belongs to a family of engines over one shared
    /// code arena. `sibling` sets it on both sides before either can run, and
    /// it never clears: once a family exists, no engine may discard or
    /// recycle the arena, because siblings hold cached blocks and link
    /// targets into it and nothing rewrites those references. Callers cannot
    /// opt out by configuration; the reclamation paths check this flag
    /// themselves.
    fn family_shared(&self) -> bool {
        self.epoch_shared.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// No native block may be on the stack, and the dispatcher must discard
    /// its pending LinkSlot pointer before calling this method. Old native
    /// code and every host pointer embedded in it become unreachable together.
    fn recycle_jit(&mut self) {
        if self.family_shared() {
            // A sibling may be executing or hold pointers into this arena;
            // the caller reports exhaustion instead of invalidating them.
            if std::env::var_os("XENORA_JIT_TRACE").is_some() {
                eprintln!("[jit-cache] recycle refused: code arena shared by sibling engines");
            }
            return;
        }
        let used = self.jit.used();
        self.retire_translations();
        // Mirror the pressure-retirement path below: `discard_code` retires
        // the epoch (as `clear` did) and advises MADV_FREE on the written
        // prefix. Safe under this method's quiescence conditions above;
        // failure is non-fatal (the epoch is already retired).
        if let Err(error) = self.jit.discard_code() {
            eprintln!("[jit-cache] host declined code-page discard: {error}");
        }
        if std::env::var_os("XENORA_JIT_TRACE").is_some() {
            eprintln!(
                "[jit-cache] recycled={} previous_used_bytes={} capacity_bytes={}",
                self.jit_recycles,
                used,
                self.jit.capacity()
            );
        }
    }

    /// Reclaim JIT space on exhaustion without discarding every block.
    ///
    /// The code cache is a bump allocator with no per-block free, so
    /// evicting map entries alone reclaims no native bytes. Instead:
    ///
    /// 1. drain both block caches and rank entries by dispatcher access
    ///    stamp (approximate LRU, coldest first);
    /// 2. evict the coldest entries until they cover a quarter of the
    ///    cached native bytes (at least one block, never all of them) —
    ///    their source copies are freed and they retranslate on demand;
    /// 3. retire and discard the code buffer exactly as `recycle_jit`
    ///    does (the caller has nulled its pending link slot, and no native
    ///    block is on the stack);
    /// 4. replay each survivor from its stored guest source into the fresh
    ///    buffer, rebuilding link records and helper operands, so the hot
    ///    ~3/4 stays resident. Fossil bytes of blocks already replaced by
    ///    a retranslation are reclaimed along the way.
    ///
    /// Replayed blocks are stamped unverified ([`RETIRED_EPOCH`]): their
    /// stored source is proven only against itself, and guest bytes may
    /// have been rewritten since they were cached, so the next dispatcher
    /// selection compares once before trusting them — the same check the
    /// pre-compaction cache would have made. Returns `false` without
    /// discarding anything when fewer than two blocks are cached, leaving
    /// the caller to fall back to a full recycle.
    fn compact_jit_cache_on_exhaustion(&mut self) -> bool {
        if self.family_shared() {
            // Compaction retires and discards the shared arena exactly like a
            // full recycle; a sibling's blocks would dangle. Report no
            // progress so the caller surfaces exhaustion.
            return false;
        }
        enum SurvivorKey {
            Full(u64),
            Limited((u64, usize)),
        }
        struct Survivor {
            key: SurvivorKey,
            block: CachedBlock,
        }

        let mut entries: Vec<Survivor> = Vec::new();
        for (rip, block) in self.block_cache.drain_entries() {
            entries.push(Survivor {
                key: SurvivorKey::Full(rip),
                block,
            });
        }
        for (key, block) in self.limited_block_cache.drain_entries() {
            entries.push(Survivor {
                key: SurvivorKey::Limited(key),
                block,
            });
        }
        if entries.len() < 2 {
            // Nothing partial to reclaim; put the entries back untouched
            // and let the caller take the recycle-all fallback.
            for survivor in entries {
                match survivor.key {
                    SurvivorKey::Full(rip) => {
                        self.block_cache.insert(rip, survivor.block);
                    }
                    SurvivorKey::Limited(key) => {
                        self.limited_block_cache.insert(key, survivor.block);
                    }
                }
            }
            return false;
        }

        let total_native: usize = entries.iter().map(|entry| entry.block.native_bytes).sum();
        // Coldest first; on a stamp tie, evict the larger block first so
        // the reclaimed quarter is reached with the fewest evictions.
        entries.sort_unstable_by(|a, b| {
            a.block
                .last_used
                .cmp(&b.block.last_used)
                .then(b.block.native_bytes.cmp(&a.block.native_bytes))
                .then(b.block.start.cmp(&a.block.start))
        });
        let target = total_native / 4;
        let mut evicted = 0usize;
        let mut evicted_bytes = 0usize;
        while (evicted_bytes < target || evicted == 0) && evicted + 1 < entries.len() {
            evicted_bytes += entries[evicted].block.native_bytes;
            evicted += 1;
        }
        // Dropping the skipped prefix frees the victims' source copies.
        let survivors: Vec<Survivor> = entries.into_iter().skip(evicted).collect();

        let used_before = self.jit.used();
        self.retire_translations();
        if let Err(error) = self.jit.discard_code() {
            eprintln!("[jit-cache] host declined code-page discard: {error}");
        }
        self.profile.jit_cache_compactions += 1;
        self.profile.blocks_evicted_by_compaction += evicted as u64;
        if std::env::var_os("XENORA_JIT_TRACE").is_some() {
            eprintln!(
                "[jit-cache] compacted: evicted={evicted} evicted_native_bytes={evicted_bytes} \
                 survivors={} previous_used_bytes={used_before} capacity_bytes={}",
                survivors.len(),
                self.jit.capacity(),
            );
        }

        let mut replayed = 0usize;
        for survivor in survivors {
            let Survivor { key, block } = survivor;
            let block_limit = match key {
                SurvivorKey::Full(_) => MAX_BLOCK_INSTRUCTIONS,
                SurvivorKey::Limited((_, limit)) => limit,
            };
            let last_used = block.last_used;
            let Some(mut cached) = self.replay_cached_block(block.start, block.source, block_limit)
            else {
                continue;
            };
            // Preserve the hotness ranking across the compaction, but not
            // the verification: see this method's documentation.
            cached.last_used = last_used;
            cached.verified_epoch = RETIRED_EPOCH;
            match key {
                SurvivorKey::Full(rip) => {
                    self.block_cache.insert(rip, cached);
                }
                SurvivorKey::Limited(limited_key) => {
                    self.limited_block_cache.insert(limited_key, cached);
                }
            }
            replayed += 1;
        }
        // The buffer was discarded even if every replay failed, so the
        // pending translation has room either way.
        replayed > 0 || evicted > 0
    }

    /// Re-emit one survivor of a compaction from its stored guest source.
    ///
    /// Mirrors the cold path of `translate_block` — same decode, emission,
    /// link-record allocation and publication, including native branch
    /// sites and helper-operand retention — but counts no translation
    /// metrics and touches no persistent cache: this block was already
    /// counted when first translated. Returns `None` if the stored source
    /// no longer decodes to itself or no longer fits; the caller simply
    /// leaves that block uncached.
    fn replay_cached_block(
        &mut self,
        start_rip: u64,
        source: std::sync::Arc<[u8]>,
        block_limit: usize,
    ) -> Option<CachedBlock> {
        let mut source_memory = GuestMemory::new();
        source_memory
            .map_region_with_data(
                start_rip,
                source.len(),
                MemoryPermissions::READ_EXECUTE,
                &source,
            )
            .ok()?;
        let decoded = decode_block(
            &source_memory,
            start_rip,
            block_limit,
            &mut self.decode_scratch,
        )
        .ok()?;
        if decoded.source.as_ref() != source.as_ref() {
            return None;
        }
        let rip = decoded.next_rip;
        let insns = self.decode_scratch.as_slice();

        let asm = &mut self.assembler;
        asm.clear();
        let links = if block_limit == MAX_BLOCK_INSTRUCTIONS {
            self.links
                .allocate(start_rip, self.native_branch_publication)
        } else {
            std::ptr::null_mut()
        };
        let link_ref = if links.is_null() {
            None
        } else {
            // SAFETY: allocated by `self.links` and not reachable elsewhere.
            Some(unsafe { &mut *links })
        };
        let EmittedWords {
            body,
            portable: _,
            helper_insns,
        } = emit_translation_with_regions(
            asm,
            &mut self.fault_guard_scratch,
            insns,
            rip,
            block_limit,
            link_ref,
            self.integer_regions,
        );

        let native_bytes = asm.instructions().len() * 4;
        let emitted = if self.native_branch_publication && !links.is_null() {
            // SAFETY: this freshly allocated record has no published target.
            let branch_words = unsafe { (*links).branch_words };
            let publication = match branch_words {
                [Some(first), Some(second)] => self
                    .jit
                    .emit_linkable_block(asm.instructions(), [first, second])
                    .map(|(block, [a, b])| (block, [Some(a), Some(b)])),
                [Some(word), None] => self
                    .jit
                    .emit_linkable_block(asm.instructions(), [word])
                    .map(|(block, [site])| (block, [Some(site), None])),
                [None, None] => self
                    .jit
                    .emit_linkable_block::<0>(asm.instructions(), [])
                    .map(|(block, [])| (block, [None, None])),
                [None, Some(_)] => Err(JitError::InvalidBranchSite),
            };
            let (block, [first, second]) =
                self.links.finish_publication(links, publication).ok()?;
            // SAFETY: Successful publication kept the link record in the arena.
            let records = unsafe { &mut *links };
            records.slots[0].branch_site = first;
            records.slots[1].branch_site = second;
            records.target.native_block = Some(block);
            records.target.body_word = body;
            self.jit.entry_ptr(block).ok()?
        } else {
            let publication = self.jit.emit_block(asm.instructions());
            self.links.finish_publication(links, publication).ok()?
        };
        // Published code may call helpers through pointers into these
        // boxed slices; retain them for the life of this code epoch.
        self.links.retain_operands(helper_insns);

        self.code_start = self.code_start.min(start_rip);
        self.code_end = self.code_end.max(rip);
        Self::note_code_pages(
            &mut self.code_pages,
            self.family_code_pages.as_deref(),
            start_rip,
            source.len() as u64,
        );
        if !links.is_null() {
            // SAFETY: owned by `self.links`; the emitted code is not running.
            let target = unsafe { std::ptr::addr_of_mut!((*links).target) };
            Self::publish_link_target(target, emitted as u64 + body as u64 * 4, RETIRED_EPOCH);
        }
        Some(CachedBlock {
            code: emitted,
            start: start_rip,
            source,
            links,
            native_bytes,
            verified_epoch: RETIRED_EPOCH,
            last_used: 0,
        })
    }

    fn retire_translations(&mut self) {
        self.advance_epoch();
        self.block_cache.clear();
        self.limited_block_cache.clear();
        self.assembler.clear();
        self.fault_guard_scratch.clear();
        self.links = SharedLinkArena::new();
        self.code_pages = CodePages::default();
        // Force the next block entry to re-adopt the family's set (which is
        // never cleared here: a sibling may still execute its blocks).
        self.code_pages_version = 0;
        self.code_start = u64::MAX;
        self.code_end = 0;
        self.jit_recycles = self.jit_recycles.saturating_add(1);
    }

    fn poll_cache_pressure(&mut self, missed_slot: &mut *mut LinkSlot) {
        #[cfg(test)]
        if let Some(&(sample, now)) = self.simulated_pressure.front() {
            if self.simulated_pressure.len() > 1 {
                self.simulated_pressure.pop_front();
            }
            self.pressure_polls += 1;
            self.apply_cache_pressure(sample, || now, missed_slot);
            return;
        }
        self.apply_cache_pressure(current_pressure(), Instant::now, missed_slot);
    }

    /// Called at dispatcher boundaries with no active native block.
    fn apply_cache_pressure(
        &mut self,
        sample: PressureSample,
        clock: impl FnOnce() -> Instant,
        missed_slot: &mut *mut LinkSlot,
    ) {
        if self.family_shared() {
            // Both reclamation responses here (advising the inactive suffix
            // and retiring the whole arena) discard code a sibling may hold
            // pointers into. Leave the policy limit alone and let the family
            // run until exhaustion is reported.
            return;
        }
        let Some(adjustment) = self
            .cache_pressure
            .as_mut()
            .and_then(|policy| policy.adjust(sample, self.jit.capacity(), clock))
        else {
            return;
        };

        let mut advised_bytes = 0;
        if adjustment.reclaim && self.jit.used() <= adjustment.publication_limit {
            match self.jit.discard_inactive_suffix() {
                Ok(bytes) => advised_bytes = bytes,
                Err(error) => {
                    eprintln!("[jit-cache] host declined inactive code-page discard: {error}")
                }
            }
        }
        if adjustment.reclaim && advised_bytes == 0 {
            #[cfg(test)]
            {
                self.pressure_retires_pending_link |= !(*missed_slot).is_null();
            }
            *missed_slot = std::ptr::null_mut();
            self.retire_translations();
            self.block_cache.shrink_to_fit();
            self.limited_block_cache.shrink_to_fit();
            self.assembler = Arm64Assembler::new();
            self.fault_guard_scratch = Vec::new();
            match self.jit.discard_code() {
                Ok(bytes) => advised_bytes = bytes,
                Err(error) => eprintln!("[jit-cache] host declined code-page discard: {error}"),
            }
        }
        self.jit.set_publication_limit(adjustment.publication_limit);
        if std::env::var_os("XENORA_JIT_TRACE").is_some() {
            eprintln!(
                "[jit-cache] pressure={:?} publication_limit_bytes={} discard_advised_bytes={advised_bytes}",
                adjustment.pressure, adjustment.publication_limit,
            );
        }
    }

    /// Experimental native branch publication for static successors.
    /// The default constructor retains the existing indirect-link path.
    pub fn new_with_native_branch_publication(capacity: usize) -> Result<Self, JitError> {
        let mut engine = Self::new(capacity)?;
        engine.native_branch_publication = true;
        Ok(engine)
    }

    /// Count successful native branch publications (including retargets).
    pub fn native_branch_publications(&self) -> usize {
        self.native_branch_publications
    }

    /// Enable or disable direct block linking; it is enabled by default.
    /// Disabled, every block returns to the dispatcher, as before linking
    /// existed, and no link is installed or followed. While hot-block
    /// profiling is enabled, links are also disabled so each block entry can
    /// be measured; disabling profiling restores this preference.
    pub fn set_block_linking(&mut self, enabled: bool) {
        self.linking = enabled;
    }

    /// Attach a bounded persistent cache. The identity must describe the
    /// current translator revision and guest image; the engine will not use
    /// entries made under any other identity.
    pub fn attach_persistent_cache(
        &mut self,
        cache: PersistentTranslationCache,
        identity: CacheIdentity,
    ) {
        self.persistent_cache = Some(Arc::new(cache));
        self.cache_identity = Some(identity);
        self.last_persistent_cache_error = None;
    }

    /// Stop using a persistent cache. Already published blocks in the in-memory
    /// code cache are unaffected.
    pub fn detach_persistent_cache(&mut self) {
        self.persistent_cache = None;
        self.cache_identity = None;
    }

    /// Stable benchmark seam: process-local cache counters, or `None` when no
    /// cache is attached. The counters are not guest timing or host speed.
    pub fn persistent_cache_snapshot(&self) -> Option<CacheBenchmarkSnapshot> {
        self.persistent_cache
            .as_ref()
            .map(|cache| cache.stats().snapshot())
    }

    /// Cumulative per-class fallback counts (index by
    /// [`FALLBACK_HISTOGRAM_NAMES`]). All zero unless the
    /// `XENORA_DBT_FALLBACK_HIST` latch was enabled for this process.
    pub fn fallback_histogram_snapshot(&self) -> [u64; FALLBACK_HISTOGRAM_CLASSES] {
        self.fallback_histogram
    }

    /// Human-readable detail of the most recent persistent-cache rejection.
    pub fn persistent_cache_error(&self) -> Option<&str> {
        self.last_persistent_cache_error.as_deref()
    }

    fn reject_persistent_cache(&mut self, error: crate::dbt_cache::CacheError) -> ExitReason {
        self.reject_persistent_cache_message(error.to_string())
    }

    fn reject_persistent_cache_message(&mut self, message: String) -> ExitReason {
        self.last_persistent_cache_error = Some(message);
        ExitReason::PersistentCacheRejected
    }

    /// Re-derive the stored ARM64 words from the entry's verified guest source.
    ///
    /// The file digest and both content digests are integrity checks, not
    /// authority: an attacker who can rewrite them must still produce words
    /// equal to a fresh translation of the bytes that are currently mapped in
    /// guest memory. Link stubs and helper-call words are rejected because a
    /// portable entry can never legitimately contain them.
    fn validate_cached_translation(
        &self,
        translation: &CachedTranslation,
        start_rip: u64,
        block_limit: usize,
    ) -> Result<Arm64Assembler, CacheError> {
        let source = translation.source();
        let mut source_memory = GuestMemory::new();
        source_memory
            .map_region_with_data(
                start_rip,
                source.len(),
                MemoryPermissions::READ_EXECUTE,
                source,
            )
            .map_err(|_| CacheError::TranslationValidation)?;
        let mut insns = Vec::new();
        let decoded = decode_block(&source_memory, start_rip, block_limit, &mut insns)
            .map_err(|_| CacheError::TranslationValidation)?;
        if decoded.source.as_ref() != source {
            return Err(CacheError::TranslationValidation);
        }
        if block_limit == MAX_BLOCK_INSTRUCTIONS
            && static_successors(&insns, decoded.next_rip).1 > 0
        {
            return Err(CacheError::TranslationValidation);
        }
        let mut asm = Arm64Assembler::new();
        let mut fault_guards = Vec::new();
        let emitted = emit_translation_words(
            &mut asm,
            &mut fault_guards,
            &insns,
            decoded.next_rip,
            block_limit,
            None,
        );
        if !emitted.portable || asm.instructions() != translation.native() {
            return Err(CacheError::TranslationValidation);
        }
        Ok(asm)
    }

    /// Enable or disable bounded hot-block execution profiling.
    ///
    /// Recording is off by default and adds no work to the dispatcher until
    /// enabled. While enabled, direct links are ignored and not installed, so
    /// every translated block entry is sampled by the dispatcher. Link metrics
    /// therefore report no links followed during a profiling run. Existing
    /// translations and verification epochs are otherwise unchanged.
    pub fn set_hot_block_profiling(&mut self, enabled: bool) {
        self.hot_profiler.enabled = enabled;
    }

    /// Clear all recorded hot-block statistics without changing whether
    /// recording is enabled.
    pub fn reset_hot_block_profile(&mut self) {
        self.hot_profiler.reset();
    }

    /// Return a bounded snapshot ordered from the most guest work to the least.
    /// The snapshot retains statistics collected before recording was disabled.
    pub fn hot_block_profile(&self) -> HotBlockProfile {
        self.hot_profiler.snapshot(self.hot_profiler.enabled)
    }

    fn links_enabled(&self) -> bool {
        self.linking && !self.hot_profiler.enabled
    }

    /// Enable or disable timing collection. Counters already accumulated are
    /// retained; disabling only stops new timing samples and helper counts.
    pub fn set_profiling(&mut self, enabled: bool) {
        self.profiling = enabled;
    }

    /// Return accumulated profile counters and current code-cache ratios.
    pub fn profile(&self) -> DbtProfileSnapshot {
        let p = self.profile;
        let used = self.jit.used();
        let capacity = self.jit.capacity();
        let ratio = |numerator: u128, denominator: u64| -> u64 {
            if denominator == 0 {
                0
            } else {
                (numerator * 1_000_000 / u128::from(denominator)) as u64
            }
        };
        let mut cached_source_bytes = 0usize;
        self.block_cache
            .for_each(|block| cached_source_bytes += block.source.len());
        self.limited_block_cache
            .for_each(|block| cached_source_bytes += block.source.len());
        DbtProfileSnapshot {
            block_selection_ns: p.block_selection_ns,
            translation_ns: p.translation_ns,
            decode_ns: p.decode_ns,
            codegen_ns: p.codegen_ns,
            jit_publish_ns: p.jit_publish_ns,
            dispatch_ns: p.dispatch_ns,
            translations: p.translations,
            translated_guest_instructions: p.translated_guest_instructions,
            guest_memory_helper_calls: p.guest_memory_helper_calls,
            verified_cache_bytes: p.verified_cache_bytes,
            epoch_skipped_verifications: p.epoch_skipped_verifications,
            jit_cache_compactions: p.jit_cache_compactions,
            blocks_evicted_by_compaction: p.blocks_evicted_by_compaction,
            code_cache_used_bytes: used,
            code_cache_capacity_bytes: capacity,
            code_cache_publication_limit_bytes: self.jit.publication_limit(),
            cached_source_bytes,
            retained_instruction_bytes: self
                .links
                .records()
                .decoded_blocks
                .iter()
                .map(|block| std::mem::size_of_val(block.as_ref()))
                .sum(),
            code_cache_utilization_ppm: ratio(u128::from(used as u64), capacity as u64),
            emitted_native_bytes_per_guest_instruction_ppm: ratio(
                u128::from(self.metrics.native_bytes_emitted as u64),
                p.translated_guest_instructions,
            ),
        }
    }

    /// Next approximate-LRU access stamp. One counter increment and one
    /// store into the already-probed cache slot per dispatcher selection:
    /// no allocation, no heap, and no search on the hit path.
    fn next_cache_access_stamp(&mut self) -> u64 {
        self.cache_access_stamp = self.cache_access_stamp.wrapping_add(1);
        if self.cache_access_stamp == 0 {
            1
        } else {
            self.cache_access_stamp
        }
    }

    /// Make every link target unverified until the dispatcher selects and
    /// checks it again.
    fn advance_epoch(&mut self) {
        use std::sync::atomic::Ordering;
        if self.epoch_shared.load(Ordering::Relaxed) {
            // The counter is shared with sibling engines, so the new epoch
            // is unique across the whole family: a value another engine
            // stamped into the shared block cache can never be mistaken for
            // this engine's own verification. A u64 does not wrap back to
            // RETIRED_EPOCH within any real run.
            self.epoch = self.epoch_source.fetch_add(1, Ordering::AcqRel) + 1;
        } else {
            // Lone engine: no sibling can observe the counter, so a plain
            // increment avoids an atomic read-modify-write on every service
            // call and chain break. `sibling` publishes this epoch into the
            // counter before any sibling can run, so the numbers are never
            // reused.
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.link_metrics.epochs += 1;
    }

    /// Adopt a sibling's epoch advance before selecting the next block.
    /// With a shared counter every advance means guest code may have
    /// changed since this engine's last verification, so cached blocks and
    /// link targets stamped with the older value must be re-verified (the
    /// dispatcher byte-compares on a stale epoch). No-op for a lone engine,
    /// which never sees a foreign advance.
    fn observe_shared_epoch(&mut self) {
        use std::sync::atomic::Ordering;
        if !self.epoch_shared.load(Ordering::Relaxed) {
            return;
        }
        let shared = self.epoch_source.load(Ordering::Acquire);
        if shared != self.epoch {
            self.epoch = shared;
        }
    }

    /// Record one translation in the local code-page snapshot and, when the
    /// engine has siblings, in the family's set. Kept as an associated
    /// function over the two fields because the callers hold `&mut` on the
    /// assembler across it.
    fn note_code_pages(
        code_pages: &mut CodePages,
        family: Option<&FamilyCodePages>,
        start: u64,
        len: u64,
    ) {
        code_pages.insert(start, len);
        if let Some(family) = family {
            family.record(start, len);
        }
    }

    /// Adopt the family's code pages before a block call, so the store test
    /// in translated code covers translations made by siblings. A lone
    /// engine returns after one `Option` test. The snapshot is taken at
    /// block entry, the same granularity as the shared-epoch observation: a
    /// page a sibling registers while this block runs is seen at the next
    /// entry.
    fn refresh_code_pages(&mut self) {
        let Some(family) = &self.family_code_pages else {
            return;
        };
        let version = family.version.load(std::sync::atomic::Ordering::Acquire);
        if version == self.code_pages_version {
            return;
        }
        let runs = family
            .pages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .runs
            .clone();
        self.code_pages.runs = runs;
        // Page-rounded bounds: a superset of the exact hull, which is all
        // the store prefilter needs.
        self.code_start = self
            .code_pages
            .runs
            .first()
            .map_or(u64::MAX, |&(first, _)| first << CODE_PAGE_SHIFT);
        self.code_end = self
            .code_pages
            .runs
            .last()
            .map_or(0, |&(_, end)| end.saturating_mul(1 << CODE_PAGE_SHIFT));
        self.code_pages_version = version;
    }

    /// Attach an import registry for automatic IAT trampoline dispatch.
    pub fn set_import_registry(&mut self, registry: crate::imports::ImportRegistry) {
        self.import_registry = Some(std::sync::Arc::new(registry));
    }

    /// Attach an already shared import registry (a sibling engine's, or a
    /// registry moved on from a latched engine during package cleanup).
    pub(crate) fn set_shared_import_registry(
        &mut self,
        registry: std::sync::Arc<crate::imports::ImportRegistry>,
    ) {
        self.import_registry = Some(registry);
    }

    /// Detach the import registry so a fresh engine can continue process
    /// cleanup after the guest ended its process. Returns the shared
    /// handle: cleanup engines take it as-is (the original engine is done).
    pub(crate) fn take_import_registry(
        &mut self,
    ) -> Option<std::sync::Arc<crate::imports::ImportRegistry>> {
        self.import_registry.take()
    }

    /// Register a host service at a synthetic guest virtual address.
    pub fn register_service<F>(&mut self, address: u64, handler: F)
    where
        F: Fn(&mut CpuState, &mut GuestMemory) -> Result<(), ExitReason> + Send + Sync + 'static,
    {
        self.services.insert(address, std::sync::Arc::new(handler));
    }

    /// Execute guest code starting at CPU RIP until HLT, budget exhaustion, or fault.
    ///
    /// Once the guest has ended its process, this engine executes nothing
    /// further: every later call reports the same exit.
    pub fn run(
        &mut self,
        cpu: &mut CpuState,
        memory: &mut GuestMemory,
        max_instructions: usize,
    ) -> ExecutionResult {
        self.run_bounded(cpu, GuestAccess::Exclusive(memory), max_instructions, true)
    }

    /// As [`Self::run`], but stop at the first block boundary that reaches the
    /// budget. Repeated slices reuse whole blocks instead of compiling a
    /// shortened one at every cutoff. The budget may be exceeded by less than
    /// one block. PAUSE, MWAITX and a taken polling-loop backedge (see
    /// `polling_loop_backedge`) can return a shorter slice, but only
    /// once the slice has executed [`WAIT_HINT_MIN_SLICE_INSTRUCTIONS`]
    /// instructions (see that constant); below it, hints are coalesced
    /// and the slice runs to its budget.
    pub(crate) fn run_slice(
        &mut self,
        cpu: &mut CpuState,
        access: GuestAccess<'_>,
        max_instructions: usize,
    ) -> ExecutionResult {
        self.run_bounded(cpu, access, max_instructions, false)
    }

    /// Both entry points go through the process-exit latch: once the guest
    /// process has exited, no guest instruction runs again, whichever guest
    /// thread the caller tries to run.
    fn run_bounded(
        &mut self,
        cpu: &mut CpuState,
        mut access: GuestAccess<'_>,
        max_instructions: usize,
        exact: bool,
    ) -> ExecutionResult {
        if let Some(status) = self.exited {
            return ExecutionResult {
                instructions_executed: 0,
                final_state: cpu.clone(),
                exit_reason: ExitReason::ProcessExit(status),
            };
        }
        if self.report_memory {
            memory_ledger::sample(self, access.read(), false);
        }
        let result = self.execute(cpu, &mut access, max_instructions, exact);
        if let ExitReason::ProcessExit(status) = result.exit_reason {
            if self.report_memory {
                memory_ledger::sample(self, access.read(), true);
            }
            self.exited = Some(status);
        }
        result
    }

    fn execute(
        &mut self,
        cpu: &mut CpuState,
        access: &mut GuestAccess<'_>,
        max_instructions: usize,
        exact: bool,
    ) -> ExecutionResult {
        let mut instructions_count = 0;
        // Block-entry armed flags, captured once per slice (see
        // `BlockEntryHooks`): the dispatch loop below then pays one
        // local test per group instead of an atomic load or a
        // `OnceLock` acquire per block entry.
        let hooks = BlockEntryHooks::capture();
        let traces_enabled = hooks.traces_enabled();
        let entry_hooks_enabled = hooks.entry_enabled();
        // `links_enabled` is likewise only mutated by `&mut self`
        // setters between runs, never while a slice executes.
        let links_enabled = self.links_enabled();
        // The expanded trace bound (`lo - 240`) is folded in here so
        // the per-block range containment below is two compares, with
        // no saturating subtraction per block entry.
        let phoenix_xciii =
            phoenix_xciii_range().map(|(lo, hi, fault)| (lo, hi, fault, lo.saturating_sub(240)));
        let step_hooks_enabled = hooks.step_enabled(phoenix_xciii.is_some());
        // Env-gated diagnostics latched once, like the gates in
        // `dbt_parts/diagnostics.rs`: an `env::var_os` read per `execute`
        // call allocated an `OsString` and locked the environment.
        static VALIDATOR_WATCH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let watch_validator =
            *VALIDATOR_WATCH.get_or_init(|| std::env::var_os("XENORA_VALIDATOR_WATCH").is_some());
        static FALLBACK_HIST: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let fallback_hist_enabled =
            *FALLBACK_HIST.get_or_init(|| std::env::var_os("XENORA_DBT_FALLBACK_HIST").is_some());
        // The host may have changed guest memory since the last run, or
        // passed another address space.
        self.advance_epoch();
        // The slot a block's exit stub could not follow, for the block the
        // dispatcher selects next.
        let mut missed_slot: *mut LinkSlot = std::ptr::null_mut();
        let monitor_pressure = self.cache_pressure.is_some();
        let mut next_pressure_poll = 0usize;
        // Keep the shared hint in place across dispatches. Generation checks
        // still happen after gate entry, even on a consecutive block.
        let mut ctx = BlockContext {
            memory_ptr: std::ptr::null_mut(),
            shared: u64::from(matches!(*access, GuestAccess::Shared { .. })),
            pending_exclusive: 0,
            faulted: 0,
            epoch: self.epoch,
            headroom: 0,
            links_followed: 0,
            missed_slot: 0,
            code_start: self.code_start,
            code_end: self.code_end,
            code_pages: std::ptr::null(),
            code_page_runs: 0,
            exit_reason: None,
            helper_instructions: 0,
            guest_memory_calls: 0,
            profile_helpers: self.profiling,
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
            fallback_hist: if fallback_hist_enabled {
                Some([0; FALLBACK_HISTOGRAM_CLASSES])
            } else {
                None
            },
            rep_retired: 0,
            budget: 0,
        };
        let mut mapping_generation = 0;

        // Env-gated guest watchpoints for the wave-38 descriptor-gate
        // investigation: dump the 14-byte RAGE descriptor at the guest
        // constructor (0x15501f4a0) and validator (0x151d78140) entries.
        while instructions_count < max_instructions {
            if watch_validator && matches!(cpu.rip, 0x151d_78140 | 0x1550_1f4a0) {
                let tag = if cpu.rip == 0x151d_78140 {
                    "VALIDATOR"
                } else {
                    "CTOR"
                };
                let desc_ptr = cpu.get(crate::cpu::Register::Rcx);
                let ret = access
                    .read()
                    .read_u64(cpu.get(crate::cpu::Register::Rsp))
                    .unwrap_or(0);
                let mut bytes = [0u8; 16];
                let read = access.read().read_bytes(desc_ptr, &mut bytes).is_ok();
                eprintln!(
                    "[validator-watch] {tag} rip={:#x} rcx={desc_ptr:#x} ret={ret:#x} read={read} bytes={:02x?}",
                    cpu.rip,
                    &bytes[..]
                );
            }
            if monitor_pressure && instructions_count >= next_pressure_poll {
                self.poll_cache_pressure(&mut missed_slot);
                next_pressure_poll = instructions_count.saturating_add(PRESSURE_POLL_INSTRUCTIONS);
            }
            // Check if current RIP is an attached import registry trampoline
            if let Some(registry) = &self.import_registry
                && registry.is_service_trampoline(cpu.rip)
            {
                self.metrics.service_calls += 1;
                let Some(dispatched) = registry.dispatch_with_access(cpu.rip, cpu, access) else {
                    // The exclusive window stayed busy: retry this
                    // trampoline on a later slice (the service has not run
                    // and RIP is unchanged).
                    return ExecutionResult {
                        instructions_executed: instructions_count,
                        final_state: cpu.clone(),
                        exit_reason: ExitReason::GuestYield,
                    };
                };
                // A service may change guest memory, its mappings and the
                // trampolines themselves.
                self.advance_epoch();
                missed_slot = std::ptr::null_mut();
                if let Err(reason) = dispatched {
                    return ExecutionResult {
                        instructions_executed: instructions_count,
                        final_state: cpu.clone(),
                        exit_reason: reason,
                    };
                }
                instructions_count += 1;
                continue;
            }

            // Check if current RIP is a registered host service
            if !self.services.is_empty()
                && let Some(service) = self.services.get(&cpu.rip)
            {
                self.metrics.service_calls += 1;
                let Some(served) = access.measured_exclusive(windows::Source::Host(cpu.rip), |memory| service(cpu, memory)) else {
                    // Retry later, as above.
                    return ExecutionResult {
                        instructions_executed: instructions_count,
                        final_state: cpu.clone(),
                        exit_reason: ExitReason::GuestYield,
                    };
                };
                self.advance_epoch();
                missed_slot = std::ptr::null_mut();
                if let Err(reason) = served {
                    return ExecutionResult {
                        instructions_executed: instructions_count,
                        final_state: cpu.clone(),
                        exit_reason: reason,
                    };
                }
                instructions_count += 1;
                continue;
            }

            if entry_hooks_enabled {
                hooks.before_block(cpu, access);
            }

            // Refresh only when a load has registered a new watch. The
            // version load stays per block entry: a module load during
            // a service call earlier in this slice must be reflected at
            // the very next block entry, so this snapshot cannot be
            // hoisted to slice start like the latched flags above.
            let watched_rips = self.watch_rips.current();
            if !watched_rips.is_empty() {
                // `watched_rips` is RIP-sorted (see `merged_watch_rips`):
                // one binary search per block entry instead of a linear
                // scan over every watched RIP.
                let (watch_lo, watch_hi) = watched_rip_range(watched_rips, cpu.rip);
                if watch_lo != watch_hi {
                    record_watched_rips(cpu, access, &watched_rips[watch_lo..watch_hi]);
                }
            }

            // Look up or translate block at cpu.rip
            let block_limit = if exact {
                (max_instructions - instructions_count).min(MAX_BLOCK_INSTRUCTIONS)
            } else {
                MAX_BLOCK_INSTRUCTIONS
            };
            let block_limit = if step_hooks_enabled {
                hooks.diagnostic_limit(cpu, access, phoenix_xciii, block_limit)
            } else {
                block_limit
            };
            // A sibling engine may have advanced the shared verification
            // epoch since the last block entry (a code-page store or a
            // service call that could write anywhere): adopt it first, so
            // the selection below re-verifies anything stamped older.
            self.observe_shared_epoch();
            let mut attempted_limit = block_limit;
            let mut block = self.get_or_compile_block(cpu.rip, access.read(), attempted_limit);
            // A decode failure can belong to a later instruction in the block.
            // Execute the current instruction alone so earlier effects retire
            // and an earlier data fault takes precedence over speculative fetch.
            if block_limit > 1
                && matches!(
                    block,
                    Err(ExitReason::IllegalInstruction(_)
                        | ExitReason::MemoryFault(_)
                        | ExitReason::GeneralProtection)
                )
            {
                attempted_limit = 1;
                block = self.get_or_compile_block(cpu.rip, access.read(), attempted_limit);
            }
            if self.recycle_jit_on_exhaustion
                && matches!(block, Err(ExitReason::JitCacheExhausted))
                && self.jit.used() != 0
            {
                missed_slot = std::ptr::null_mut();
                // First response: evict the coldest quarter of cached
                // blocks by access stamp and replay the survivors into a
                // fresh buffer. Only if the pending block still does not
                // fit fall back to discarding every translation.
                if self.compact_jit_cache_on_exhaustion() {
                    block = self.get_or_compile_block(cpu.rip, access.read(), attempted_limit);
                }
                if matches!(block, Err(ExitReason::JitCacheExhausted)) && self.jit.used() != 0 {
                    self.recycle_jit();
                    block = self.get_or_compile_block(cpu.rip, access.read(), attempted_limit);
                }
            }

            let selected = match block {
                Ok(selected) => selected,
                Err(reason) => {
                    // A fetch or decode fault of a guest instruction may be
                    // caught by the guest's own exception handlers.
                    emit_fault_diagnostics("decode", &reason, cpu, access.read());
                    phoenix_xciii_dump(cpu);
                    let Some(dispatched) = access.measured_exclusive(windows::Source::DecodeFault, |memory| {
                        crate::exceptions::dispatch_fault(reason, true, cpu, memory)
                    }) else {
                        // A shared slice cannot dispatch: keep the original
                        // reason (a Halt stays a Halt, a fault stays that
                        // fault) instead of inventing one.
                        return ExecutionResult {
                            instructions_executed: instructions_count,
                            final_state: cpu.clone(),
                            exit_reason: reason,
                        };
                    };
                    self.advance_epoch();
                    missed_slot = std::ptr::null_mut();
                    let exit = match dispatched {
                        Ok(()) => {
                            instructions_count += 1;
                            continue;
                        }
                        Err(stop) => stop,
                    };
                    return ExecutionResult {
                        instructions_executed: instructions_count,
                        final_state: cpu.clone(),
                        exit_reason: exit,
                    };
                }
            };
            let slot = std::mem::replace(&mut missed_slot, std::ptr::null_mut());
            self.install_link(slot, &selected, cpu.rip);

            // Execute native ARM64 translated block!
            // Signature: extern "C" fn(cpu_state_ptr: *mut u64, guest_memory_ctx: *mut (GuestMemory, ExitReason)) -> u32
            // Returns: number of guest instructions executed in the block
            // that returned. Each link followed before it used up the
            // length of the block it left from `BlockContext::headroom`.
            type BlockFn = unsafe extern "C" fn(*mut u64, *mut BlockContext) -> u32;
            let block_fn: BlockFn = unsafe { std::mem::transmute(selected.code) };

            // After a block, the dispatcher would select a full block again
            // only with a whole block of budget left for `run`, and with any
            // budget left for a slice.
            let remaining = max_instructions - instructions_count;
            let mut headroom = match (links_enabled && phoenix_xciii.is_none(), exact) {
                (false, _) => 0,
                (true, true) => remaining.saturating_sub(MAX_BLOCK_INSTRUCTIONS),
                (true, false) => remaining - 1,
            };
            if monitor_pressure {
                headroom = headroom.min(next_pressure_poll.saturating_sub(instructions_count));
            }
            let headroom = headroom as u64;
            // A sibling may have translated a block since this engine's
            // last entry; the store test must cover its page too.
            self.refresh_code_pages();
            ctx.memory_ptr = access.read() as *const GuestMemory as *mut GuestMemory;
            ctx.pending_exclusive = 0;
            ctx.faulted = 0;
            ctx.epoch = self.epoch;
            ctx.headroom = headroom;
            ctx.links_followed = 0;
            ctx.missed_slot = 0;
            ctx.code_start = self.code_start;
            ctx.code_end = self.code_end;
            ctx.code_pages = self.code_pages.runs.as_ptr();
            ctx.code_page_runs = self.code_pages.runs.len();
            ctx.exit_reason = None;
            ctx.helper_instructions = 0;
            ctx.guest_memory_calls = 0;
            // Vector operands overwrite scratch before reading it. Empty
            // both dense ranges and force the first probe to reset its cache.
            ctx.fast_guest_end = 0;
            ctx.fast_guest_end2 = 0;
            ctx.fast_epoch = 0;
            ctx.wait_hint = 0;
            ctx.rep_retired = 0;
            ctx.budget = remaining as u64;

            self.metrics.dbt_dispatches += 1;
            let cpu_raw_ptr = cpu as *mut CpuState as *mut u64;
            // Lazy: `bool::then` would evaluate `Instant::now()` eagerly
            // on every block dispatch even with profiling off.
            let dispatch_started = if self.profiling {
                Some(Instant::now())
            } else {
                None
            };
            // Acquire before changing FPCR: a retry must leave the host
            // floating-point environment untouched.
            let Ok(block_permit) = access.enter_block() else {
                return ExecutionResult {
                    instructions_executed: instructions_count,
                    final_state: cpu.clone(),
                    exit_reason: ExitReason::GuestYield,
                };
            };
            // The gate can park us at enter_block. Only check the generation
            // after entry, before a helper could dereference a cached lock.
            if ctx.shared != 0 {
                refresh_block_mappings(&mut mapping_generation, &mut ctx.shared_page);
            }
            // Mirror a non-reset guest MXCSR (FTZ/DAZ or non-nearest
            // rounding, typically enabled by physics/audio code after the
            // opening scene) into the host FPCR for this block call only,
            // restoring the host value immediately after (see
            // `guest_fpcr`). The reset-state fast path costs one branch.
            // A mid-block LDMXCSR takes effect from the next block: the
            // mirror is per dispatch, not per instruction.
            let saved_fpcr = if cpu.mxcsr.0 & (MXCSR_FTZ | MXCSR_DAZ | MXCSR_RC_MASK) != 0 {
                let host = host_fpcr();
                let guest = guest_fpcr(cpu.mxcsr.0, host);
                (guest != host).then(|| {
                    set_host_fpcr(guest);
                    host
                })
            } else {
                None
            };
            let insns_in_block = unsafe { block_fn(cpu_raw_ptr, &mut ctx) };
            if let Some(host) = saved_fpcr {
                set_host_fpcr(host);
            }
            drop(block_permit);
            if let Some(started) = dispatch_started {
                self.profile.dispatch_ns += started.elapsed().as_nanos();
            }
            // A bulk REP MOVS/STOS retires once in the block but one step per
            // element in the interpreter; the helper records the difference.
            let executed = (headroom - ctx.headroom) as usize
                + insns_in_block as usize
                + ctx.rep_retired as usize;
            instructions_count += executed;
            self.metrics.instructions_executed += executed;
            self.metrics.interpreter_fallbacks += ctx.helper_instructions as usize;
            if let Some(hist) = &mut ctx.fallback_hist {
                for (total, delta) in self.fallback_histogram.iter_mut().zip(hist) {
                    *total += u64::from(std::mem::take(delta));
                }
                crate::cpu::publish_dbt_fallback_histogram(&self.fallback_histogram);
            }
            self.profile.guest_memory_helper_calls += ctx.guest_memory_calls;
            self.link_metrics.links_followed += ctx.links_followed as usize;
            if self.hot_profiler.enabled {
                self.hot_profiler.record(
                    selected.key,
                    executed,
                    selected.source_len,
                    selected.native_bytes,
                );
            }
            if ctx.epoch != self.epoch || ctx.exit_reason.is_some() {
                // Guest code may have changed, or a fault dispatch may write
                // guest memory next.
                self.advance_epoch();
            }

            if ctx.pending_exclusive != 0 {
                // A translated-code helper needed an exclusive view of guest
                // memory (shared semantics fallback, locked RMW) and stopped
                // the block instead of taking one mid-block. Run exactly this
                // instruction at the block boundary, where the quiescence gate
                // can hold every other slice out of its blocks, then resume.
                let rip = cpu.rip;
                let mut retired = 1;
                ctx.rep_retired = 0;
                let retried = access.measured_exclusive(windows::Source::InstructionRetry, |memory| {
                    let insn = decode_exclusive_retry(memory, rip)?;
                    // Keep the exclusive window bounded. A partial repeat
                    // resumes at the same RIP with the remaining count.
                    if insn.rep && !cpu.df
                        && matches!(insn.op, Op::Movs | Op::Stos)
                        && !traces_enabled && phoenix_xciii.is_none()
                        && !va_watch_enabled() && !pc_watch_enabled()
                        && !guest_word_watch_armed(memory)
                        && insn.memory().is_none_or(|operand| operand.segment.is_none())
                    {
                        let count = cpu.get(Register::Rcx)
                            .min(REP_STRING_CHUNK_ELEMENTS)
                            .min(max_instructions.saturating_sub(instructions_count) as u64);
                        let bytes = count * u64::from(insn.size);
                        let dst = cpu.get(Register::Rdi);
                        let src = cpu.get(Register::Rsi);
                        // Keep faults, aliased physical pages, and writes to
                        // the instruction being repeated on the scalar path.
                        if count > 1
                            && (dst >= insn.next_rip() || dst.saturating_add(bytes) <= rip)
                            && memory.dense_write_span(dst, bytes).is_some()
                            && (insn.op == Op::Stos || memory.dense_read_span(src, bytes).is_some())
                            && let Some(result) = execute_rep_string(&mut ctx, count, cpu, memory, &insn)
                        {
                            retired = ctx.rep_retired as usize
                                + usize::from(result.is_ok() && cpu.rip != rip);
                            return result.map(|()| None);
                        }
                    }
                    // `execute` commits RIP itself: an ordinary instruction
                    // advances it (a repeated string instruction may leave it
                    // on the same RIP), while a branch, call or return
                    // installs its own target. Forcing the fall-through here
                    // would skip a memory-indirect dispatch - the shared
                    // retry path is exactly where `jmp`/`call [iat]` run -
                    // and leave a call's pushed return address unmatched.
                    x86_exec::execute(cpu, memory, &insn)
                });
                match retried {
                    Some(Ok(None)) => {
                        instructions_count += retired;
                        self.metrics.instructions_executed += retired;
                        self.metrics.interpreter_fallbacks += 1;
                        ctx.shared_page = Default::default();
                        continue;
                    }
                    Some(Ok(Some(reason))) | Some(Err(reason)) => {
                        if ctx.rep_retired != 0 {
                            instructions_count += ctx.rep_retired as usize;
                            self.metrics.instructions_executed += ctx.rep_retired as usize;
                        }
                        // The instruction itself ended the guest or faulted:
                        // hand the reason to the normal exit path below.
                        ctx.exit_reason = Some(reason);
                    }
                    None => {
                        return ExecutionResult {
                            instructions_executed: instructions_count,
                            final_state: cpu.clone(),
                            exit_reason: ExitReason::GuestYield,
                        };
                    }
                }
            }
            if let Some(exit) = ctx.exit_reason {
                phoenix_xciii_dump(cpu);
                // A guest instruction's fault may be caught by the guest's
                // own exception handlers; RIP is at that instruction.
                emit_fault_diagnostics("execute", &exit, cpu, access.read());
                let Some(dispatched) = access.measured_exclusive(windows::Source::ExecutionExit, |memory| {
                    crate::exceptions::dispatch_fault(exit, false, cpu, memory)
                }) else {
                    // A shared slice cannot dispatch: keep the original reason.
                    return ExecutionResult {
                        instructions_executed: instructions_count,
                        final_state: cpu.clone(),
                        exit_reason: exit,
                    };
                };
                let exit = match dispatched {
                    Ok(()) => continue,
                    Err(stop) => stop,
                };
                return ExecutionResult {
                    instructions_executed: instructions_count,
                    final_state: cpu.clone(),
                    exit_reason: exit,
                };
            }
            // The scheduler requeues an exhausted slice at the back. GuestYield
            // would count an extra service call and normally requeue at the front.
            // Exact-budget runs have no scheduler and simply continue.
            if !exact
                && ctx.wait_hint != 0
                && instructions_count >= WAIT_HINT_MIN_SLICE_INSTRUCTIONS
            {
                break;
            }
            if ctx.missed_slot != 0 {
                self.link_metrics.link_fallbacks += 1;
                missed_slot = ctx.missed_slot as *mut LinkSlot;
            }
        }

        ExecutionResult {
            instructions_executed: instructions_count,
            final_state: cpu.clone(),
            exit_reason: ExitReason::StepLimitExceeded,
        }
    }

    /// Atomic views of the link words shared with a sibling engine's exit
    /// stub.
    ///
    /// `emit_link_exit` loads a [`LinkSlot`]'s target, then that
    /// [`LinkTarget`]'s `verified_epoch`, then its `body`, with ordinary
    /// loads. A stub can run on another host thread while this engine's
    /// dispatcher updates the same records, so every Rust-side access goes
    /// through these helpers:
    ///
    /// - a target's body is only replaced while its epoch is
    ///   [`RETIRED_EPOCH`] (retired with release ordering first), and the
    ///   authorising epoch is stored with release ordering last, so a stub
    ///   that observes a live epoch also observes the body it names;
    /// - a slot's target is stored with release ordering, so a stub that
    ///   observes the new target also observes the epoch published before
    ///   it (the target load is address-dependent on the epoch load, which
    ///   AArch64 orders).
    ///
    /// Otherwise a stub could pair a live epoch with a body from another
    /// publication and branch into code the dispatcher no longer vouches
    /// for. A stub that reads a retired or stale epoch returns to the
    /// dispatcher, which reinstalls the link.
    ///
    /// Ordering reference:
    /// <https://doc.rust-lang.org/std/sync/atomic/enum.Ordering.html>.
    /// AArch64 memory-model references:
    /// <https://developer.arm.com/documentation/100941/latest/> and
    /// <https://developer.arm.com/documentation/102336/latest/>.
    fn link_word(word: *mut u64) -> *mut std::sync::atomic::AtomicU64 {
        word.cast()
    }

    fn load_link_word(word: *mut u64) -> u64 {
        // SAFETY: `word` is an 8-byte aligned link field in the link arena,
        // which outlives every engine that can reach it. `AtomicU64` has
        // the same size and alignment as `u64`.
        unsafe { (*Self::link_word(word)).load(std::sync::atomic::Ordering::Acquire) }
    }

    fn store_link_word(word: *mut u64, value: u64) {
        // SAFETY: as in `load_link_word`.
        unsafe { (*Self::link_word(word)).store(value, std::sync::atomic::Ordering::Release) }
    }

    fn link_epoch_word(target: *mut LinkTarget) -> *mut u64 {
        // SAFETY: `addr_of_mut!` forms a place without reading through
        // `target`; the caller passes a live link record.
        unsafe { std::ptr::addr_of_mut!((*target).verified_epoch) }
    }

    fn link_body_word(target: *mut LinkTarget) -> *mut u64 {
        // SAFETY: as in `link_epoch_word`.
        unsafe { std::ptr::addr_of_mut!((*target).body) }
    }

    fn link_slot_target_word(slot: *mut LinkSlot) -> *mut u64 {
        // SAFETY: as in `link_epoch_word`.
        unsafe { std::ptr::addr_of_mut!((*slot).target) }
    }

    fn load_link_epoch(target: *mut LinkTarget) -> u64 {
        Self::load_link_word(Self::link_epoch_word(target))
    }

    fn load_link_slot_target(slot: *mut LinkSlot) -> u64 {
        Self::load_link_word(Self::link_slot_target_word(slot))
    }

    fn store_link_slot_target(slot: *mut LinkSlot, target: u64) {
        Self::store_link_word(Self::link_slot_target_word(slot), target);
    }

    /// Publish a target's `body` and the `epoch` that authorises it.
    ///
    /// Retiring the epoch first is what makes the pair observable as a
    /// pair: a stub that sampled the old epoch before the body changed
    /// falls back to the dispatcher instead of following the old body
    /// under a live epoch, and the release store of the new epoch orders
    /// the body store before it.
    fn publish_link_target(target: *mut LinkTarget, body: u64, epoch: u64) {
        Self::store_link_word(Self::link_epoch_word(target), RETIRED_EPOCH);
        // SAFETY: the record is owned by the link arena and its epoch is
        // retired, so no stub follows this body while it is replaced.
        unsafe {
            (*Self::link_word(Self::link_body_word(target)))
                .store(body, std::sync::atomic::Ordering::Relaxed);
        }
        Self::store_link_word(Self::link_epoch_word(target), epoch);
    }

    /// Point `slot`, which a block's exit stub could not follow, at the block
    /// the dispatcher then selected for the actual successor RIP. Return
    /// slots publish only a data pointer, never a patched branch.
    fn install_link(&mut self, slot: *mut LinkSlot, selected: &SelectedBlock, rip: u64) {
        if slot.is_null() || selected.links.is_null() || !self.links_enabled() {
            return;
        }
        // SAFETY: slots and targets belong to the shared arena. Siblings
        // may read the published pointer, so update it atomically. Only
        // the exclusive native publication mode has branch sites.
        unsafe {
            if (*slot).static_rip.is_some_and(|fixed| fixed != rip)
                || (*selected.links).target.start != rip
            {
                return;
            }
            let target = std::ptr::addr_of!((*selected.links).target) as u64;
            if Self::load_link_slot_target(slot) != target {
                if (*slot).static_rip.is_some()
                    && let Some(site) = (*slot).branch_site.as_mut()
                {
                    // The dispatcher exclusively owns this engine and no
                    // translated code is executing. Publish before changing
                    // the data target, so its epoch and direct branch always
                    // refer to the same translation.
                    let target_record = &(*selected.links).target;
                    let published = match target_record.native_block {
                        Some(block) => self.jit.link_branch(site, block, target_record.body_word),
                        None => Err(JitError::InvalidCodeHandle),
                    };
                    if published.is_ok() {
                        self.native_branch_publications += 1;
                    } else if self.jit.unlink_branch(site).is_err() {
                        // A failed unlink must never make a stale direct
                        // branch reachable under a newly verified target.
                        Self::store_link_slot_target(slot, 0);
                        return;
                    }
                }
                // Release: the target's epoch was published before this
                // pointer, so a stub that observes the new target also
                // observes the epoch that authorises its body.
                Self::store_link_slot_target(slot, target);
                self.link_metrics.links_installed += 1;
            }
        }
    }

    fn get_or_compile_block(
        &mut self,
        rip: u64,
        memory: &GuestMemory,
        block_limit: usize,
    ) -> Result<SelectedBlock, ExitReason> {
        let started = self.profiling.then(Instant::now);
        let result = self.select_block(rip, memory, block_limit);
        if let Some(started) = started {
            self.profile.block_selection_ns += started.elapsed().as_nanos();
        }
        if let Some(hybrid) = &mut self.hybrid
            && let Ok(selected) = &result
        {
            hybrid.observe(memory, selected);
        }
        result
    }

    fn select_block(
        &mut self,
        rip: u64,
        memory: &GuestMemory,
        block_limit: usize,
    ) -> Result<SelectedBlock, ExitReason> {
        let key = (rip, block_limit);
        let epoch = self.epoch;
        let stamp = self.next_cache_access_stamp();
        let probe = if block_limit == MAX_BLOCK_INSTRUCTIONS {
            self.block_cache.probe_selection(
                rip,
                memory,
                epoch,
                stamp,
                self.selection_hints.slot(rip),
            )
        } else {
            None
        };
        if let Some(BlockProbe::Hit { code, links, source_len, native_bytes, compared }) = probe {
            self.metrics.cache_hits += 1;
            if compared {
                self.link_metrics.bytes_verified += source_len;
                self.profile.verified_cache_bytes += source_len as u64;
            } else {
                self.profile.epoch_skipped_verifications += 1;
            }
            return Ok(SelectedBlock { code, links, key, source_len, native_bytes });
        }
        self.select_slow(key, memory, stamp, probe)
    }

    // Keep compiler and publication temporaries out of the full-block hit
    // frame. Carry the first result through, including a stale link target.
    #[inline(never)]
    fn select_slow(
        &mut self,
        key: (u64, usize),
        memory: &GuestMemory,
        stamp: u64,
        mut probe: Option<BlockProbe>,
    ) -> Result<SelectedBlock, ExitReason> {
        let (rip, block_limit) = key;
        let epoch = self.epoch;
        if block_limit == MAX_BLOCK_INSTRUCTIONS {
            // A selection repeats only when a sibling sharing this cache
            // replaces an entry between the unlocked verification and the
            // restamp, or wins the publication of a block this engine just
            // translated. The miss is counted once across those repeats.
            let mut miss_counted = false;
            loop {
                match probe {
                    Some(BlockProbe::Hit {
                        code,
                        links,
                        source_len,
                        native_bytes,
                        compared,
                    }) => {
                        if !miss_counted {
                            self.metrics.cache_hits += 1;
                        }
                        if compared {
                            self.link_metrics.bytes_verified += source_len;
                            self.profile.verified_cache_bytes += source_len as u64;
                        } else {
                            self.profile.epoch_skipped_verifications += 1;
                        }
                        return Ok(SelectedBlock {
                            code,
                            links,
                            key,
                            source_len,
                            native_bytes,
                        });
                    }
                    Some(BlockProbe::Stale { links }) => {
                        // Blocks linked to the old translation fall back to the
                        // dispatcher from now on. A stale block stays cached when
                        // its new translation fails, so it is retired only once.
                        // SAFETY: as before, the record belongs to the entry this
                        // engine just probed and no translated code runs for it.
                        if !links.is_null() {
                            // SAFETY: the record belongs to the entry this
                            // engine just probed. Retire with release ordering
                            // so a stub on a sibling thread that observes the
                            // retired epoch also stops following the body.
                            let target = unsafe { std::ptr::addr_of_mut!((*links).target) };
                            if Self::load_link_epoch(target) != RETIRED_EPOCH {
                                Self::store_link_word(Self::link_epoch_word(target), RETIRED_EPOCH);
                                self.link_metrics.targets_retired += 1;
                            }
                        }
                        self.metrics.blocks_invalidated += 1;
                        if !miss_counted {
                            self.metrics.cache_misses += 1;
                        }
                        let mut compiled = self.compile_block(rip, memory, block_limit)?;
                        compiled.verified_epoch = epoch;
                        compiled.last_used = stamp;
                        let selected = SelectedBlock {
                            code: compiled.code,
                            links: compiled.links,
                            key,
                            source_len: compiled.source.len(),
                            native_bytes: compiled.native_bytes,
                        };
                        // Replace the stale entry: a translation that no
                        // longer matches guest memory must never be executed
                        // again. A concurrent inserter may replace it once
                        // more; the next selection verifies what is published
                        // then.
                        self.block_cache.insert(rip, compiled);
                        return Ok(selected);
                    }
                    None => {
                        if !miss_counted {
                            self.metrics.cache_misses += 1;
                            miss_counted = true;
                        }
                        let mut compiled = self.compile_block(rip, memory, block_limit)?;
                        compiled.verified_epoch = epoch;
                        compiled.last_used = stamp;
                        let ours = std::sync::Arc::clone(&compiled.source);
                        // Publish once per key. If a sibling published while
                        // this block was translated, its translation wins and
                        // is probed - and verified - on the next pass instead
                        // of being overwritten by ours.
                        let published = self.block_cache.insert_if_absent(rip, compiled);
                        if std::sync::Arc::ptr_eq(&published.source, &ours) {
                            return Ok(SelectedBlock {
                                code: published.code,
                                links: published.links,
                                key,
                                source_len: published.source.len(),
                                native_bytes: published.native_bytes,
                            });
                        }
                    }
                }
                probe = probe_with_hint(
                    &self.block_cache,
                    &rip,
                    memory,
                    epoch,
                    stamp,
                    self.selection_hints.slot(rip),
                );
            }
        }

        // Keep budget-limited blocks separate so they cannot shorten a later run.
        let mut miss_counted = false;
        loop {
            match probe_block(&self.limited_block_cache, &key, memory, epoch, stamp) {
                Some(BlockProbe::Hit {
                    code,
                    source_len,
                    native_bytes,
                    compared,
                    ..
                }) => {
                    if !miss_counted {
                        self.metrics.cache_hits += 1;
                    }
                    if compared {
                        self.link_metrics.bytes_verified += source_len;
                        self.profile.verified_cache_bytes += source_len as u64;
                    } else {
                        self.profile.epoch_skipped_verifications += 1;
                    }
                    return Ok(SelectedBlock {
                        code,
                        links: std::ptr::null_mut(),
                        key,
                        source_len,
                        native_bytes,
                    });
                }
                Some(BlockProbe::Stale { .. }) => {
                    self.metrics.blocks_invalidated += 1;
                    if !miss_counted {
                        self.metrics.cache_misses += 1;
                    }
                    let mut compiled = self.compile_block(rip, memory, block_limit)?;
                    compiled.verified_epoch = epoch;
                    compiled.last_used = stamp;
                    let selected = SelectedBlock {
                        code: compiled.code,
                        links: std::ptr::null_mut(),
                        key,
                        source_len: compiled.source.len(),
                        native_bytes: compiled.native_bytes,
                    };
                    self.limited_block_cache.insert(key, compiled);
                    return Ok(selected);
                }
                None => {
                    if !miss_counted {
                        self.metrics.cache_misses += 1;
                        miss_counted = true;
                    }
                    let mut compiled = self.compile_block(rip, memory, block_limit)?;
                    compiled.verified_epoch = epoch;
                    compiled.last_used = stamp;
                    let ours = std::sync::Arc::clone(&compiled.source);
                    let published = self.limited_block_cache.insert_if_absent(key, compiled);
                    if std::sync::Arc::ptr_eq(&published.source, &ours) {
                        return Ok(SelectedBlock {
                            code: published.code,
                            links: std::ptr::null_mut(),
                            key,
                            source_len: published.source.len(),
                            native_bytes: published.native_bytes,
                        });
                    }
                }
            }
        }
    }

    fn compile_block(
        &mut self,
        start_rip: u64,
        memory: &GuestMemory,
        block_limit: usize,
    ) -> Result<CachedBlock, ExitReason> {
        if !self.profiling {
            return self.translate_block(start_rip, memory, block_limit);
        }
        let started = Instant::now();
        let result = self.translate_block(start_rip, memory, block_limit);
        self.profile.translation_ns += started.elapsed().as_nanos();
        result
    }

    fn translate_block(
        &mut self,
        start_rip: u64,
        memory: &GuestMemory,
        block_limit: usize,
    ) -> Result<CachedBlock, ExitReason> {
        let lookup = self
            .persistent_cache
            .as_ref()
            .zip(self.cache_identity.as_ref())
            .map(|(cache, identity)| cache.lookup(identity, start_rip, block_limit, memory));
        if let Some(lookup) = lookup {
            match lookup {
                Ok(Some(translation)) => {
                    // Digest checks alone are not authority to execute bytes.
                    // Re-derive the ARM64 words from the verified guest source
                    // before the code reaches the executable cache.
                    let words = match self.validate_cached_translation(
                        &translation,
                        start_rip,
                        block_limit,
                    ) {
                        Ok(words) => words,
                        Err(error) => {
                            if let Some(cache) = self.persistent_cache.as_ref() {
                                cache.record_validation_rejection();
                            }
                            return Err(self.reject_persistent_cache(error));
                        }
                    };
                    let native_bytes = words.instructions().len() * 4;
                    let emitted = self
                        .jit
                        .emit_block(words.instructions())
                        .map_err(|_| ExitReason::JitCacheExhausted)?;
                    self.metrics.native_bytes_emitted += native_bytes;
                    let source = translation.into_source();
                    self.profile.verified_cache_bytes += source.len() as u64;
                    self.code_start = self.code_start.min(start_rip);
                    self.code_end = self
                        .code_end
                        .max(start_rip.wrapping_add(source.len() as u64));
                    Self::note_code_pages(
                        &mut self.code_pages,
                        self.family_code_pages.as_deref(),
                        start_rip,
                        source.len() as u64,
                    );
                    return Ok(CachedBlock {
                        code: emitted,
                        start: start_rip,
                        source: source.into(),
                        // Restored blocks never carry direct links. Their
                        // successors go through the dispatcher, which
                        // re-checks the source whenever the epoch changes.
                        links: std::ptr::null_mut(),
                        native_bytes,
                        // The persistent lookup just proved these bytes
                        // against current guest memory in this epoch.
                        verified_epoch: self.epoch,
                        last_used: 0,
                    });
                }
                Ok(None) => {}
                Err(error) => return Err(self.reject_persistent_cache(error)),
            }
        }

        if block_limit == MAX_BLOCK_INSTRUCTIONS
            && let Some(hybrid) = &mut self.hybrid
            && let Some(prepared) = hybrid.take(start_rip, memory)
        {
            return self.publish_prepared(start_rip, prepared);
        }

        // Decode the whole block first: lowering needs to know whether a later
        // instruction observes the flags an earlier one produces.
        let decode_started = self.profiling.then(Instant::now);
        let decoded_block = decode_block(memory, start_rip, block_limit, &mut self.decode_scratch)?;
        if let Some(started) = decode_started {
            self.profile.decode_ns += started.elapsed().as_nanos();
        }
        let DecodedBlock {
            next_rip: rip,
            source,
        } = decoded_block;
        let insns = self.decode_scratch.as_slice();

        let codegen_started = self.profiling.then(Instant::now);
        // Reuse the emission buffer across cold block translations.
        let asm = &mut self.assembler;
        asm.clear();

        // Only full blocks link, from and to: a budget-limited block is
        // selected only when less than a full block of budget is left. Every
        // full block can be a target, whatever its own last instruction.
        let links = if block_limit == MAX_BLOCK_INSTRUCTIONS {
            self.links
                .allocate(start_rip, self.native_branch_publication)
        } else {
            std::ptr::null_mut()
        };
        let link_ref = if links.is_null() {
            None
        } else {
            // SAFETY: allocated by `self.links` and not reachable elsewhere.
            Some(unsafe { &mut *links })
        };
        let emitted_words = emit_translation_with_regions(
            asm,
            &mut self.fault_guard_scratch,
            insns,
            rip,
            block_limit,
            link_ref,
            self.integer_regions,
        );
        if let Some(started) = codegen_started {
            self.profile.codegen_ns += started.elapsed().as_nanos();
        }
        let EmittedWords {
            body,
            portable,
            helper_insns,
        } = emitted_words;

        let native_bytes = asm.instructions().len() * 4;
        let publish_started = self.profiling.then(Instant::now);
        let emitted = if self.native_branch_publication && !links.is_null() {
            // SAFETY: this freshly allocated record has no published target.
            let branch_words = unsafe { (*links).branch_words };
            let publication = match branch_words {
                [Some(first), Some(second)] => self
                    .jit
                    .emit_linkable_block(asm.instructions(), [first, second])
                    .map(|(block, [a, b])| (block, [Some(a), Some(b)])),
                [Some(word), None] => self
                    .jit
                    .emit_linkable_block(asm.instructions(), [word])
                    .map(|(block, [site])| (block, [Some(site), None])),
                [None, None] => self
                    .jit
                    .emit_linkable_block::<0>(asm.instructions(), [])
                    .map(|(block, [])| (block, [None, None])),
                [None, Some(_)] => Err(JitError::InvalidBranchSite),
            };
            let (block, [first, second]) = self.links.finish_publication(links, publication)?;
            // SAFETY: Successful publication kept the link record in the arena.
            let records = unsafe { &mut *links };
            records.slots[0].branch_site = first;
            records.slots[1].branch_site = second;
            records.target.native_block = Some(block);
            records.target.body_word = body;
            self.jit.entry_ptr(block)
        } else {
            let publication = self.jit.emit_block(asm.instructions());
            Ok(self.links.finish_publication(links, publication)?)
        };
        // Once the bytes are published, their helper operands must stay live
        // through the code epoch, even if a later validation or cache step fails.
        self.links.retain_operands(helper_insns);
        let emitted = emitted.map_err(|_| ExitReason::JitCacheExhausted)?;
        if let Some(started) = publish_started {
            self.profile.jit_publish_ns += started.elapsed().as_nanos();
        }
        self.metrics.blocks_compiled += 1;
        self.metrics.native_bytes_emitted += native_bytes;
        self.profile.translations += 1;
        self.profile.translated_guest_instructions += insns.len() as u64;
        // Stores into these bytes must end a chain from now on.
        self.code_start = self.code_start.min(start_rip);
        self.code_end = self.code_end.max(rip);
        Self::note_code_pages(
            &mut self.code_pages,
            self.family_code_pages.as_deref(),
            start_rip,
            source.len() as u64,
        );
        if !links.is_null() {
            // SAFETY: owned by `self.links`; the emitted code is not running.
            let target = unsafe { std::ptr::addr_of_mut!((*links).target) };
            Self::publish_link_target(target, emitted as u64 + body as u64 * 4, self.epoch);
        }

        let source = if portable
            && let Some((cache, identity)) = self
                .persistent_cache
                .as_ref()
                .zip(self.cache_identity.as_ref())
        {
            let translation = CachedTranslation::new(
                start_rip,
                block_limit,
                source,
                asm.instructions().to_vec().into_boxed_slice(),
                true,
            );
            if let Err(error) = cache.insert(identity, &translation) {
                return Err(self.reject_persistent_cache(error));
            }
            translation.into_source()
        } else {
            source
        };

        Ok(CachedBlock {
            code: emitted,
            start: start_rip,
            source: source.into(),
            links,
            native_bytes,
            // Decoded from current guest memory in this epoch; the
            // dispatcher selection that inserts this block restamps it.
            verified_epoch: self.epoch,
            last_used: 0,
        })
    }
}

include!("dbt_parts/translate.rs");
include!("dbt_parts/emitter.rs");
include!("dbt_parts/runtime.rs");
#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbt_cache::{
        CacheLimits, PersistentTranslationCache, default_identity, tamper_native_with_valid_digests,
    };
    use crate::memory::{MemoryError, MemoryPermissions};

    /// Per-flag liveness (#1903), kept in its own file.
    mod flag_liveness {
        use super::*;
        include!("dbt_flag_liveness_tests.rs");
    }

    include!("dbt_parts/tests.rs");
    include!("dbt_parts/shared_tests.rs");

    #[test]
    fn dispatch_context_counts_rep_once_across_exact_block_boundaries() {
        // REP STOSB; JMP next; NOP; JMP next; NOP; HLT.
        let (mut engine, mut cpu, mut memory) =
            fixture(&[0xf3, 0xaa, 0xeb, 0, 0x90, 0xeb, 0, 0x90, 0xf4]);
        engine.set_block_linking(false);
        memory
            .map_region(SHARED_DATA, 32, MemoryPermissions::READ_WRITE)
            .unwrap();
        cpu.set(Register::Rdi, SHARED_DATA);
        cpu.set(Register::Rcx, 32);
        let result = engine.run(&mut cpu, &mut memory, 36);
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
        assert_eq!(result.instructions_executed, 36);
        assert_eq!(engine.metrics.instructions_executed, 36);
        assert_eq!(cpu.rip, ENTRY + 8);
        assert_eq!(cpu.get(Register::Rdi), SHARED_DATA + 32);
    }

    #[test]
    fn dispatch_context_clears_shared_retry_before_next_block() {
        // Bulk REP STOSB; JMP next; INC eax; HLT.
        let (mut engine, mut cpu, mut memory) = fixture(&[0xf3, 0xaa, 0xeb, 0, 0xff, 0xc0, 0xf4]);
        engine.set_block_linking(false);
        memory
            .map_region(SHARED_DATA, 150, MemoryPermissions::READ_WRITE)
            .unwrap();
        cpu.set(Register::Rdi, SHARED_DATA);
        cpu.set(Register::Rcx, 150);
        cpu.set(Register::Rax, 1);
        let result = engine.run_slice(&mut cpu, GuestAccess::shared(&memory).unwrap(), 256);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.instructions_executed, 153);
        assert_eq!(memory.read_u8(SHARED_DATA + 149).unwrap(), 1);
        assert_eq!(cpu.get(Register::Rax), 2);
    }

    #[test]
    fn shared_short_stos_counts_one_step_even_with_zero_count() {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                SHARED_CODE,
                5,
                MemoryPermissions::READ_EXECUTE,
                &[0xf3, 0xaa, 0xf3, 0xaa, 0xf4],
            )
            .unwrap();
        memory
            .map_region(SHARED_DATA, 1, MemoryPermissions::READ_WRITE)
            .unwrap();
        let mut engine = DbtEngine::new(1 << 20).unwrap();
        let mut cpu = CpuState::new(SHARED_CODE, 0);
        cpu.set(Register::Rcx, 1);
        cpu.set(Register::Rax, 0xab);
        cpu.set(Register::Rdi, SHARED_DATA);
        let result = engine.run_slice(&mut cpu, GuestAccess::shared(&memory).unwrap(), 100);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(result.instructions_executed, 3);
        assert_eq!(engine.metrics.instructions_executed, 3);
        assert_eq!(cpu.get(Register::Rdi), SHARED_DATA + 1);
        assert_eq!(memory.read_u8(SHARED_DATA).unwrap(), 0xab);
    }

    /// A sibling executes translations made by another engine, so its store
    /// test must know those blocks' code pages, not only the pages it
    /// translated itself. The second engine below runs entirely from the
    /// first engine's cache; before the family shared its code-page set, its
    /// page set stayed empty and a store into that code would not have ended
    /// its chain (the epoch would not advance, so the stale block stayed
    /// trusted).
    #[test]
    fn a_sibling_registers_code_pages_of_shared_translations() {
        let code = mov_eax(1);
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(ENTRY, 0x1000, MemoryPermissions::READ_EXECUTE, &code)
            .unwrap();
        let mut first = DbtEngine::new(64 * 1024).unwrap();
        first
            .select_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
            .unwrap();
        let mut second = first.sibling();
        let mut cpu = CpuState::new(ENTRY, 0);
        // A full-block budget keeps the cache key equal to the one the first
        // engine published (a shorter budget would select a limited block).
        let result = second.run(&mut cpu, &mut memory, MAX_BLOCK_INSTRUCTIONS);
        assert_eq!(result.exit_reason, ExitReason::Halt);
        assert_eq!(
            second.metrics.blocks_compiled, 0,
            "the sibling must execute the shared translation instead of translating again"
        );
        assert!(
            CodePages::touches(&second.code_pages.runs, ENTRY, code.len() as u64),
            "a store into a shared block's page must end the sibling's chain"
        );
        assert!(second.code_start <= ENTRY);
        assert!(second.code_end >= ENTRY + code.len() as u64);
        // The parent's own set is unchanged: sharing adds a view, it does
        // not move the pages out of the engine that translated them.
        assert!(CodePages::touches(
            &first.code_pages.runs,
            ENTRY,
            code.len() as u64
        ));
    }
}

/// Diagnose a transfer to NULL without changing guest state. A stack word
/// is only a candidate return address; every possible CALL ending there is
/// decoded independently, and only zero-valued targets are reported.
fn phoenix_v26_null_call(cpu: &CpuState, memory: &GuestMemory) -> Vec<String> {
    if cpu.rip != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let rsp = cpu.get(Register::Rsp);
    let Some(ret) = memory.read_u64(rsp).ok() else {
        return out;
    };
    let mut before = cpu.clone();
    let Some(old_rsp) = rsp.checked_add(8) else {
        return out;
    };
    before.gpr[Register::Rsp as usize] = old_rsp;
    for n in 1..=15u64 {
        let Some(at) = ret.checked_sub(n) else {
            continue;
        };
        let Ok(insn) = decode(at, |p| memory.fetch_instruction_byte(p)) else {
            continue;
        };
        if insn.op != Op::Call || insn.next_rip() != ret {
            continue;
        }
        let (slot, value) = match insn.rm {
            Some(RmOperand::Mem(ref operand)) => {
                let slot = x86_exec::address(&before, operand);
                (Some(slot), memory.read_u64(slot).ok())
            }
            Some(RmOperand::Reg(reg)) if !reg.high => {
                (None, before.gpr.get(usize::from(reg.index)).copied())
            }
            _ if insn.encoding == Encoding::Rel => (None, Some(insn.imm)),
            _ => continue,
        };
        if value == Some(0) {
            out.push(format!("[PHOENIX-V26-NULL-CALL] candidate={at:#x} return={ret:#x} slot={slot:0x?} target=0x0 encoding={:?}", insn.encoding));
        }
    }
    // RCX is only a possible Windows-x64 this pointer. Never assume that it
    // denotes a COM object, nor repair or dereference it outside valid RAM.
    let object = cpu.get(Register::Rcx);
    if let Ok(table) = memory.read_u64(object) {
        out.push(format!(
            "[PHOENIX-V26-OBJECT] rcx={object:#x} first_word={table:#x}"
        ));
        if table != 0 {
            let entries: Vec<_> = (0..16u64)
                .map(|i| {
                    table
                        .checked_add(i * 8)
                        .and_then(|p| memory.read_u64(p).ok())
                })
                .collect();
            out.push(format!(
                "[PHOENIX-V26-OBJECT] candidate_table_first_16={entries:0x?}"
            ));
        }
    }
    out
}

#[cfg(test)]
#[test]
fn phoenix_v26_null_call_witness() {
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            0x1000,
            0x1000,
            MemoryPermissions::READ_EXECUTE,
            &[0xff, 0x50, 0x08],
        )
        .unwrap();
    memory
        .map_region(0x2000, 0x2000, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory.write_u64(0x2000, 0x1003).unwrap();
    memory.write_u64(0x3008, 0).unwrap();
    let mut cpu = CpuState::new(0, 0x2000);
    cpu.gpr[Register::Rax as usize] = 0x3000;
    let before = cpu.clone();
    let lines = phoenix_v26_null_call(&cpu, &memory);
    assert!(
        lines
            .iter()
            .any(|s| s.contains("candidate=0x1000") && s.contains("target=0x0"))
    );
    assert_eq!(cpu, before);
    memory.write_u64(0x3008, 0x1000).unwrap();
    assert!(
        !phoenix_v26_null_call(&cpu, &memory)
            .iter()
            .any(|s| s.contains("candidate=0x1000"))
    );
}

/// Guest lock spin (owner-free cmpxchg retry with a PAUSE stub, the
/// 0x140004b40 shape) makes progress across scheduled slices and
/// acquires once the holder frees the lock word between slices. The
/// first slice must execute at least [`WAIT_HINT_MIN_SLICE_INSTRUCTIONS`]
/// guest instructions before a PAUSE hint may end it: coalescing keeps
/// one spin iteration from becoming a full scheduler turn. A warm
/// first acquisition on the same engine precedes the contended second
/// one, so cached blocks and links are exercised on the contended path.
#[cfg(test)]
#[test]
fn lock_cmpxchg_spin_progresses_across_coalesced_slices() {
    const BASE: u64 = 0x1000;
    const LOCK: u64 = 0x4000;
    const STACK: u64 = 0x8000;
    // spin: mov rax, r14; lock cmpxchg [rsi], r15; je done
    //       call pause_stub; dec ebp; jne spin; mov eax, 0x2A; hlt
    // done: mov eax, 0x11; hlt
    // pause_stub: pause; ret
    let code = [
        0x4C, 0x89, 0xF0, // mov rax, r14
        0xF0, 0x4C, 0x0F, 0xB1, 0x3E, // lock cmpxchg [rsi], r15
        0x74, 0x0F, // je done
        0xE8, 0x10, 0x00, 0x00, 0x00, // call pause_stub
        0xFF, 0xCD, // dec ebp
        0x75, 0xED, // jne spin
        0xB8, 0x2A, 0x00, 0x00, 0x00, // mov eax, 0x2A (spin exhausted: park path)
        0xF4, // hlt
        0xB8, 0x11, 0x00, 0x00, 0x00, // done: mov eax, 0x11 (acquired)
        0xF4, // hlt
        0xF3, 0x90, 0xC3, // pause_stub: pause; ret
    ];
    let free = 0xFFFF_FFFF_0000_0000u64;
    let desired = 0x0000_002A_0000_0001u64;
    let contended = 0x0000_0007_0000_0001u64;
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(BASE, code.len(), MemoryPermissions::READ_EXECUTE, &code)
        .unwrap();
    memory
        .map_region_with_data(LOCK, 16, MemoryPermissions::READ_WRITE, &[0u8; 16])
        .unwrap();
    memory
        .map_region_with_data(STACK, 0x1000, MemoryPermissions::READ_WRITE, &[0u8; 0x1000])
        .unwrap();
    memory.write_u64(LOCK, free).unwrap();
    let mut engine = DbtEngine::new(64 * 1024).unwrap();
    let mut cpu = CpuState::new(BASE, STACK + 0x800);
    cpu.set(Register::Rsi, LOCK);
    cpu.set(Register::R14, free);
    cpu.set(Register::R15, desired);

    // Warm first acquisition on the free lock.
    cpu.set(Register::Rbp, 3);
    let warm = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 1024);
    assert_eq!(warm.exit_reason, ExitReason::Halt);
    assert_eq!(cpu.get(Register::Rax), 0x11);
    assert_eq!(memory.read_u64(LOCK).unwrap(), desired);

    // Second, contended acquisition: the spin count must drain by
    // whole iterations inside the first slice, not one PAUSE per turn.
    memory.write_u64(LOCK, contended).unwrap();
    cpu.rip = BASE;
    cpu.set(Register::Rsp, STACK + 0x800);
    cpu.set(Register::Rbp, 200);
    let first = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 4096);
    assert_eq!(first.exit_reason, ExitReason::StepLimitExceeded);
    assert!(
        first.instructions_executed >= WAIT_HINT_MIN_SLICE_INSTRUCTIONS,
        "first contended slice ended after {} instructions",
        first.instructions_executed
    );
    let ebp_after_first = cpu.get(Register::Rbp) & 0xFFFF_FFFF;
    assert!(
        ebp_after_first < 200,
        "spin count made no progress in first slice (ebp={ebp_after_first})"
    );
    assert_eq!(memory.read_u64(LOCK).unwrap(), contended);

    // The holder frees the lock between slices; the spin must observe
    // it through the cmpxchg retry and acquire well before the count
    // (already partly drained) runs out.
    memory.write_u64(LOCK, free).unwrap();
    let mut slices = 0;
    loop {
        let result = engine.run_slice(&mut cpu, GuestAccess::Exclusive(&mut memory), 4096);
        slices += 1;
        assert!(slices < 100, "contended spin did not acquire after release");
        if result.exit_reason == ExitReason::Halt {
            break;
        }
        assert_eq!(result.exit_reason, ExitReason::StepLimitExceeded);
    }
    assert_eq!(cpu.get(Register::Rax), 0x11);
    assert_eq!(memory.read_u64(LOCK).unwrap(), desired);
    assert!(cpu.get(Register::Rbp) & 0xFFFF_FFFF > 0);
}

/// The native reference port #1067 shape: a `SAR`/`SHL` by CL whose masked count is
/// zero must leave the destination and every flag exactly as the
/// preceding `CMP` left them (Intel SDM: the count is masked first, and
/// a zero masked count changes nothing). #1067 was a lifted-code bug
/// where the zero-count path still wrote flags (PF flipped). Xenora
/// lowers ordinary shifts through the shared semantics, whose
/// `shift()` returns `None` on a masked-zero count; this pins that at
/// the DBT level against hand-derived SDM expectations, plus the
/// CL=200 cases (masked to 8) the #1067 report called out.
#[cfg(test)]
#[test]
fn shift_by_cl_masked_zero_preserves_flags_in_dbt() {
    use crate::cpu::Interpreter;
    // mov edx, 0x8d; cmp edx, 0   -> CF=0 ZF=0 SF=0 PF=1 OF=0 (0x8d: four bits)
    const CMP_PF: [u8; 8] = [0xBA, 0x8D, 0x00, 0x00, 0x00, 0x83, 0xFA, 0x00];
    fn run_both(code_parts: &[&[u8]]) -> (CpuState, CpuState) {
        let mut code: Vec<u8> = Vec::new();
        for part in code_parts {
            code.extend_from_slice(part);
        }
        code.push(0xF4); // hlt
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(
                0x1000,
                code.len(),
                MemoryPermissions::READ_WRITE_EXECUTE,
                &code,
            )
            .unwrap();
        let mut dbt_cpu = CpuState::new(0x1000, 0);
        let mut engine = DbtEngine::new(64 * 1024).unwrap();
        let dbt = engine.run(&mut dbt_cpu, &mut memory, 64);
        assert_eq!(dbt.exit_reason, ExitReason::Halt);
        let mut interp_cpu = CpuState::new(0x1000, 0);
        let mut interp_memory = GuestMemory::new();
        interp_memory
            .map_region_with_data(
                0x1000,
                code.len(),
                MemoryPermissions::READ_WRITE_EXECUTE,
                &code,
            )
            .unwrap();
        let interp = Interpreter::new(interp_cpu.clone(), &mut interp_memory, 64).run();
        assert_eq!(interp.exit_reason, ExitReason::Halt);
        interp_cpu = interp.final_state;
        assert_eq!(dbt_cpu, interp_cpu, "DBT and interpreter diverged");
        (dbt_cpu, interp_cpu)
    }
    let mov_ecx = |cl: u8| [0xB9, cl, 0x00, 0x00, 0x00];
    // sar eax, cl with CL=64: masked count 0 on a 32-bit operand.
    let (cpu, _) = run_both(&[
        &mov_ecx(64),
        &[0xB8, 0x00, 0x00, 0x00, 0x80], // mov eax, 0x80000000
        &CMP_PF,
        &[0xD3, 0xF8], // sar eax, cl
    ]);
    assert_eq!(cpu.get(Register::Rax), 0x8000_0000);
    assert!(cpu.flags.pf, "masked-zero sar clobbered PF");
    assert!(!cpu.flags.cf && !cpu.flags.zf && !cpu.flags.sf && !cpu.flags.of);
    // shl eax, cl with CL=0.
    let (cpu, _) = run_both(&[
        &mov_ecx(0),
        &[0xB8, 0x00, 0x00, 0x00, 0x80],
        &CMP_PF,
        &[0xD3, 0xE0], // shl eax, cl
    ]);
    assert_eq!(cpu.get(Register::Rax), 0x8000_0000);
    assert!(cpu.flags.pf, "zero-count shl clobbered PF");
    assert!(!cpu.flags.cf && !cpu.flags.zf && !cpu.flags.sf && !cpu.flags.of);
    // shr eax, cl with CL=128: masked count 0 on a 32-bit operand.
    let (cpu, _) = run_both(&[
        &mov_ecx(128),
        &[0xB8, 0x34, 0x12, 0x00, 0x80],
        &CMP_PF,
        &[0xD3, 0xE8], // shr eax, cl
    ]);
    assert_eq!(cpu.get(Register::Rax), 0x8000_1234_u64 & 0xFFFF_FFFF);
    assert!(cpu.flags.pf, "masked-zero shr clobbered PF");
    // sar eax, cl with CL=200: masked to 8. 0x80000000 sar 8 = 0xFF800000,
    // CF = bit 7 of the source = 0, SF=1, PF=1 (low byte 0x00), ZF=0.
    let (cpu, _) = run_both(&[
        &mov_ecx(200),
        &[0xB8, 0x00, 0x00, 0x00, 0x80],
        &CMP_PF,
        &[0xD3, 0xF8],
    ]);
    assert_eq!(cpu.get(Register::Rax), 0xFF80_0000);
    assert!(!cpu.flags.cf && cpu.flags.sf && cpu.flags.pf && !cpu.flags.zf);
    // shl rax, cl (64-bit) with CL=64: masked count 0.
    let (cpu, _) = run_both(&[
        &mov_ecx(64),
        &[0x48, 0xB8, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80], // mov rax, 0x8000000000000001
        &CMP_PF,
        &[0x48, 0xD3, 0xE0], // shl rax, cl
    ]);
    assert_eq!(cpu.get(Register::Rax), 0x8000_0000_0000_0001);
    assert!(cpu.flags.pf && !cpu.flags.cf && !cpu.flags.zf && !cpu.flags.sf);
    // sar rax, cl (64-bit) with CL=200: masked to 8.
    let (cpu, _) = run_both(&[
        &mov_ecx(200),
        &[0x48, 0xB8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80], // mov rax, i64::MIN
        &CMP_PF,
        &[0x48, 0xD3, 0xF8], // sar rax, cl
    ]);
    assert_eq!(cpu.get(Register::Rax), 0xFF80_0000_0000_0000);
    assert!(!cpu.flags.cf && cpu.flags.sf && !cpu.flags.zf);
}

// PHOENIX_FIRST_LIGHT_V26
