// SPDX-License-Identifier: GPL-3.0-or-later

//! Debugger-grade guest stack walk for a body that never returns
//! (diagnostic only, opt-in).
//!
//! `XENORA_STACK_WALK_RIP` names one or more live guest code ranges, in the
//! same syntax as the waiter trace (comma-separated single addresses or
//! inclusive `lo:hi` ranges). Every scheduler snapshot walks the saved
//! context of each parked guest thread with the real unwind machinery
//! (`RtlLookupFunctionEntry` + `RtlVirtualUnwind`, the same code the SEH
//! dispatcher uses: [`crate::exceptions::lookup`] and
//! [`crate::exceptions::virtual_unwind`]), so each frame is derived from the
//! image's `.pdata`/`.xdata` for the exact instruction pointer, never from a
//! guessed return address on the stack. A frame in a function without
//! unwind data is marked `leaf` and uses the x64 ABI return slot at `RSP`;
//! the walk stops instead of continuing past an implausible frame.
//!
//! When a walked chain still contains one of the configured ranges after
//! `XENORA_STACK_WALK_MS` milliseconds (default 30000), the walk dumps, once
//! per bounded round (`XENORA_STACK_WALK_MAX`, default 4):
//!
//! - every frame of that thread as guest RIP plus image RVA, RSP, the next
//!   RIP and whether the frame came from unwind data or the leaf slot;
//! - all 16 general registers and the GS base;
//! - the wait the scheduler has recorded for the thread (object type and
//!   state, mutex owner TEB, SRW/section lock address, address wait, sleep or
//!   threadpool deadline);
//! - a one-line summary of every other live thread with its saved RIP, its
//!   pending wait and the first frames of its own chain, so the holder of a
//!   contended lock can be matched to the waiter by TEB.
//!
//! Output is bounded by the frame limit and the dump cap. The walk is
//! read-only: it reads guest memory and `try_lock`s waitable objects, never
//! signals, wakes or mutates anything.

use crate::cpu::{CpuState, Register};
use crate::memory::GuestMemory;
use crate::services::threads::ThreadTable;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::{Mutex, OnceLock};

/// Register names indexed like [`CpuState::gpr`].
const REGISTER_NAMES: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];

struct Config {
    ranges: Vec<RangeInclusive<u64>>,
    threshold_ms: u64,
    max_dumps: u32,
    max_frames: usize,
    /// Dump every parked thread after the threshold, not only threads whose
    /// chain contains one of `ranges`. Used when the chain is expected to be
    /// truncated by a frame shape the walk cannot follow yet.
    all: bool,
}

fn parse_hex_text(text: &str) -> Option<u64> {
    let text = text.trim();
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u64::from_str_radix(text, 16).ok()
}

/// Parse the comma-separated single-address/`lo:hi` range spec.
fn parse_ranges(spec: &str) -> Vec<RangeInclusive<u64>> {
    spec.split(',')
        .filter_map(|token| {
            let token = token.trim();
            match token.split_once(':') {
                Some((lo, hi)) => {
                    let lo = parse_hex_text(lo)?;
                    let hi = parse_hex_text(hi)?;
                    (lo <= hi).then_some(lo..=hi)
                }
                None => {
                    let at = parse_hex_text(token)?;
                    Some(at..=at)
                }
            }
        })
        .collect()
}

fn config() -> Option<&'static Config> {
    static CONFIG: OnceLock<Option<Config>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let spec = std::env::var("XENORA_STACK_WALK_RIP").ok()?;
            let ranges = parse_ranges(&spec);
            if ranges.is_empty() {
                return None;
            }
            let number = |name: &str, default: u64| {
                std::env::var(name)
                    .ok()
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .unwrap_or(default)
            };
            Some(Config {
                ranges,
                threshold_ms: number("XENORA_STACK_WALK_MS", 30_000),
                max_dumps: number("XENORA_STACK_WALK_MAX", 4).min(64) as u32,
                max_frames: number("XENORA_STACK_WALK_FRAMES", 64).clamp(4, 512) as usize,
                all: std::env::var_os("XENORA_STACK_WALK_ALL").is_some_and(|value| value == "1"),
            })
        })
        .as_ref()
}

#[derive(Clone, Copy)]
enum FrameKind {
    /// Unwound from the image's unwind data.
    Unwind,
    /// Function without unwind data; the x64 ABI return slot at RSP.
    Leaf,
    /// Synthetic service trampoline at `IMPORT_TRAMPOLINE_BASE_VA`: a bare
    /// jump target reached by `call`, so the return address is at RSP and
    /// no unwind data exists for it.
    Trampoline,
    /// Callback-task return sentinel: the interrupted guest context is the
    /// registered callback frame, not the Xenora-managed stack.
    Callback,
    /// The unwind failed here; the chain ends.
    Failed,
}

/// Whether `rip` is one of the synthetic service trampolines the import
/// registry exposes (`IMPORT_TRAMPOLINE_BASE_VA + index * stride`). Those
/// addresses are outside every image, so the ordinary in-image leaf rule
/// does not cover them; the trampoline itself is a bare jump target.
fn service_trampoline(rip: u64) -> bool {
    rip >= crate::imports::IMPORT_TRAMPOLINE_BASE_VA
        && (rip - crate::imports::IMPORT_TRAMPOLINE_BASE_VA)
            .is_multiple_of(crate::imports::IMPORT_TRAMPOLINE_STRIDE)
}

struct WalkFrame {
    rip: u64,
    rsp: u64,
    next_rip: u64,
    next_rsp: u64,
    handler: Option<(u64, u64)>,
    kind: FrameKind,
}

/// Walk a guest context with the real unwind machinery. Read-only and
/// bounded by `max` frames; the chain stops at a failed unwind, a frame
/// outside every known image, a non-advancing stack, or a zero return.
fn walk_frames(memory: &GuestMemory, start: &CpuState, max: usize) -> Vec<WalkFrame> {
    let mut ctx = start.clone();
    let mut frames = Vec::new();
    while frames.len() < max {
        let rip = ctx.rip;
        if rip == 0 {
            break;
        }
        let rsp = ctx.get(Register::Rsp);
        if rip == crate::imports::CALLBACK_RETURN {
            // A callback task parked itself: the real interrupted context is
            // the frame the dispatcher registered for this TEB and stack slot
            // (the same lookup the dispatcher makes when the task resumes).
            let Some(frame) = memory.callback_frames.get(&(ctx.gs_base, rsp)) else {
                break;
            };
            let (resume, after) = frame.resume_context();
            ctx.rip = resume;
            ctx.set(Register::Rsp, after);
            frames.push(WalkFrame {
                rip,
                rsp,
                next_rip: resume,
                next_rsp: after,
                handler: None,
                kind: FrameKind::Callback,
            });
            continue;
        }
        if service_trampoline(rip) {
            // A synthetic service trampoline is a bare jump target entered by
            // `call`: the guest return address is the top of stack and there
            // is no unwind data for it.
            let Ok(next) = memory.read_u64(rsp) else {
                break;
            };
            if next == 0 {
                break;
            }
            ctx.set(Register::Rsp, rsp.wrapping_add(8));
            ctx.rip = next;
            frames.push(WalkFrame {
                rip,
                rsp,
                next_rip: next,
                next_rsp: rsp.wrapping_add(8),
                handler: None,
                kind: FrameKind::Trampoline,
            });
            continue;
        }
        match crate::exceptions::lookup(memory, rip) {
            Ok(Some((base, entry))) => {
                match crate::exceptions::virtual_unwind(memory, base, entry, &mut ctx, 0) {
                    Ok(frame) => {
                        let next_rsp = ctx.get(Register::Rsp);
                        frames.push(WalkFrame {
                            rip,
                            rsp,
                            next_rip: ctx.rip,
                            next_rsp,
                            handler: frame.handler,
                            kind: FrameKind::Unwind,
                        });
                        if next_rsp <= rsp {
                            break;
                        }
                    }
                    Err(_) => {
                        frames.push(WalkFrame {
                            rip,
                            rsp,
                            next_rip: 0,
                            next_rsp: rsp,
                            handler: None,
                            kind: FrameKind::Failed,
                        });
                        break;
                    }
                }
            }
            Ok(None) => {
                if !crate::exceptions::in_image(memory, rip) {
                    break;
                }
                let Ok(next) = memory.read_u64(rsp) else {
                    break;
                };
                if next == 0 {
                    break;
                }
                ctx.set(Register::Rsp, rsp.wrapping_add(8));
                ctx.rip = next;
                frames.push(WalkFrame {
                    rip,
                    rsp,
                    next_rip: next,
                    next_rsp: rsp.wrapping_add(8),
                    handler: None,
                    kind: FrameKind::Leaf,
                });
            }
            Err(_) => break,
        }
    }
    frames
}

struct Seen {
    first_ms: u64,
    dumps: u32,
}

fn rva_text(address: u64, image: Option<(u64, u64)>) -> String {
    match image {
        Some((base, size)) if address >= base && address - base < size => {
            format!("rva={:#x}", address - base)
        }
        _ => "rva=?".to_owned(),
    }
}

fn kind_text(kind: FrameKind) -> &'static str {
    match kind {
        FrameKind::Unwind => "unwind",
        FrameKind::Leaf => "leaf",
        FrameKind::Trampoline => "trampoline",
        FrameKind::Callback => "callback",
        FrameKind::Failed => "failed",
    }
}

fn print_chain(tag: &str, frames: &[WalkFrame], image: Option<(u64, u64)>, limit: usize) {
    for (index, frame) in frames.iter().take(limit).enumerate() {
        eprintln!(
            "[stack-walk]   {tag}frame={index} rip={:#x} {} rsp={:#x} next_rip={:#x} {} next_rsp={:#x} {} handler={:?}",
            frame.rip,
            rva_text(frame.rip, image),
            frame.rsp,
            frame.next_rip,
            rva_text(frame.next_rip, image),
            frame.next_rsp,
            kind_text(frame.kind),
            frame.handler,
        );
    }
    if frames.len() > limit {
        eprintln!(
            "[stack-walk]   {tag}... {} more frames",
            frames.len() - limit
        );
    }
}

/// Dump one live guest context's unwound chain (direct-mode diagnostic,
/// opt-in via `XENORA_DIRECT_STACK_DUMP=1`). The cooperative scheduler's
/// `watch` only sees contexts in the thread table; direct workers own their
/// `CpuState` locally, so the direct loop hands its main context here.
pub(crate) fn dump_context(memory: &GuestMemory, cpu: &CpuState, tag: &str) {
    let image = memory
        .main_image
        .map(|main| (main.base, u64::from(main.size)));
    let frames = walk_frames(memory, cpu, 64);
    let mut regs = String::new();
    for (index, name) in REGISTER_NAMES.iter().enumerate() {
        use std::fmt::Write as _;
        let _ = write!(regs, " {name}={:#x}", cpu.gpr[index]);
    }
    eprintln!(
        "[stack-walk] {tag} rip={:#x} {} rsp={:#x} frames={} regs{regs} gs={:#x}",
        cpu.rip,
        rva_text(cpu.rip, image),
        cpu.get(Register::Rsp),
        frames.len(),
        cpu.gs_base
    );
    print_chain(&format!("{tag} "), &frames, image, 64);
}

/// Sample every parked thread once per scheduler snapshot. `main_id` is the
/// main guest thread, `now_ms` a monotonic millisecond clock and `image` the
/// main image `(base, size)` used only for RVA formatting.
pub(crate) fn watch(
    table: &ThreadTable,
    memory: &GuestMemory,
    main_id: u32,
    now_ms: u64,
    image: Option<(u64, u64)>,
) {
    let Some(config) = config() else {
        return;
    };
    static SEEN: Mutex<BTreeMap<u32, Seen>> = Mutex::new(BTreeMap::new());
    let mut seen = SEEN.lock().expect("stack walk state");
    for (id, thread) in &table.threads {
        let Some(cpu) = thread.cpu.as_ref() else {
            continue;
        };
        let frames = walk_frames(memory, cpu, config.max_frames);
        let stalled = config.all
            || frames.iter().any(|frame| {
                config
                    .ranges
                    .iter()
                    .any(|range| range.contains(&frame.rip) || range.contains(&frame.next_rip))
            });
        if !stalled {
            seen.remove(id);
            continue;
        }
        let entry = seen.entry(*id).or_insert(Seen {
            first_ms: now_ms,
            dumps: 0,
        });
        let outstanding_ms = now_ms.saturating_sub(entry.first_ms);
        if outstanding_ms < config.threshold_ms || entry.dumps >= config.max_dumps {
            continue;
        }
        entry.dumps += 1;
        let dump = entry.dumps;
        eprintln!(
            "[stack-walk] thread={id} main={} teb={:#x} run={:?} dump={dump} outstanding_ms={outstanding_ms} rip={:#x} {} rsp={:#x}",
            *id == main_id,
            thread.teb,
            thread.run,
            cpu.rip,
            rva_text(cpu.rip, image),
            cpu.get(Register::Rsp),
        );
        let mut regs = String::new();
        for (index, name) in REGISTER_NAMES.iter().enumerate() {
            use std::fmt::Write as _;
            let _ = write!(regs, " {name}={:#x}", cpu.gpr[index]);
        }
        eprintln!("[stack-walk]   regs{regs} gs={:#x}", cpu.gs_base);
        print_chain("", &frames, image, config.max_frames);
        eprintln!(
            "[stack-walk]   wait={}",
            table
                .describe_wait(thread.teb)
                .unwrap_or_else(|| "none".to_owned())
        );
        for (peer_id, peer) in &table.threads {
            if peer_id == id {
                continue;
            }
            let (peer_rip, peer_frames) = match peer.cpu.as_ref() {
                Some(peer_cpu) => (
                    format!("{:#x}", peer_cpu.rip),
                    walk_frames(memory, peer_cpu, config.max_frames.min(16)),
                ),
                None => ("running".to_owned(), Vec::new()),
            };
            eprintln!(
                "[stack-walk]   peer thread={peer_id} main={} teb={:#x} run={:?} rip={peer_rip} wait={}",
                *peer_id == main_id,
                peer.teb,
                peer.run,
                table
                    .describe_wait(peer.teb)
                    .unwrap_or_else(|| "none".to_owned()),
            );
            print_chain("peer ", &peer_frames, image, 16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_ranges;

    #[test]
    fn ranges_accept_singles_and_inclusive_spans() {
        let ranges = parse_ranges("0x10, 0x20:0x2f,0x30:0x2f,garbage");
        assert_eq!(ranges, vec![0x10..=0x10, 0x20..=0x2f]);
    }
}
