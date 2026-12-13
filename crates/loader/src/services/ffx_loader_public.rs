// SPDX-License-Identifier: GPL-3.0-or-later
//! Public FidelityFX loader ABI, restricted to provider discovery and pure
//! upscaler queries. The public Xbox-GDK-Samples AMD_FSR sample uses the same
//! ffxFunctions table for amd_fidelityfx_loader_xbox.dll and the PC loader.
//! No effect provider is available on this host (no DLSS/FSR folder answers,
//! as in larp's no-folder run): creation reports NO_PROVIDER; invalid
//! context operations fail. No GPU work or fabricated context handles.
//!
//! Query answers mirror the AMD SDK loader (`ffx_api.cpp` `ffxQuery` plus
//! `ffx_query_fallback.cpp`) with zero providers, which is what a
//! no-upscaler profile reports: a null-context GET_VERSIONS answers OK with
//! count 0 — the feature-detect decline a guest can act on from frame one —
//! and provider-dependent queries decline NO_PROVIDER with their outputs
//! zero-filled (the loader's null-context fallback defaults). Three queries
//! are exceptions, answered locally from the descriptor alone exactly as
//! larp's layer answers them with no FSR provider
//! (`larp-gpu/src/dlss.rs` `query`, its local branch): the jitter phase
//! count and jitter offset are pure arithmetic the title's temporal
//! rendering needs even when no upscaler will ever run, and the GPU-memory
//! query reports zero usage. The upscale-ratio query (0x10002) has no
//! local arm in larp either: it falls through to UNKNOWN_DESCTYPE with its
//! output untouched, and so does it here. A chained backend descriptor
//! only routes a query to a provider in the SDK, so with none it changes
//! no answer.
//!
//! Larp issue #81 taxonomy, applied to Xenora: a title that stays on its
//! FidelityFX/FSR path (its own mode 7) while creation fails here dispatches
//! against a context that was never made, so every dispatch is dropped and
//! the scene the upscaler would write stays unwritten. Whether the guest
//! falls back to its own upscaler (larp's mode 7 -> 6 TAA2 rewrite is larp's
//! detour of guest code; Xenora does not rewrite guest picks) is the guest's
//! decision. The bounded `[ffx-no-provider]` lines below exist so that shape
//! is distinguishable in a log from unrelated black frames; they change no
//! guest-visible result beyond the query contract above.
use std::sync::atomic::{AtomicU64, Ordering};

use crate::imports::{ImportRegistry, ServiceStatus, Win64Args};
use crate::memory::GuestMemory;

const DLL: &str = "amd_fidelityfx_loader_xbox.dll";
const OK: u64 = 0;
const UNKNOWN: u64 = 2;
const NO_PROVIDER: u64 = 4;
const PARAM: u64 = 6;
const VERSIONS: u64 = 4;
const RATIO: u64 = 0x10002;
const RESOLUTION: u64 = 0x10003;
const PHASE_COUNT: u64 = 0x10004;
const JITTER: u64 = 0x10005;
const GPU_MEMORY: u64 = 0x10008;
const GPU_MEMORY_V2: u64 = 0x10009;
/// No-provider/new-desctype code the SDK loader's fallback substitutes for
/// the V2 memory query when its usage output pointer is present.
const NO_SUPPORT_NEW_DESCTYPE: u64 = 7;
const EFFECT_MASK: u64 = 0x00ff_0000;
const EFFECT_COUNT: u64 = 6;

fn read64(m: &GuestMemory, p: u64, o: u64) -> Option<u64> {
    m.read_u64(p.checked_add(o)?).ok()
}
fn read32(m: &GuestMemory, p: u64, o: u64) -> Option<u32> {
    m.read_u32(p.checked_add(o)?).ok()
}
/// FSR's Halton number (radical inverse), verbatim from
/// `ffx_fsr3upscaler.cpp` as mirrored in larp's `dlss.rs` `halton`.
/// Callers pass a positive index.
fn halton(index: i32, base: i32) -> f32 {
    let (mut f, mut result) = (1.0f32, 0.0f32);
    let mut current = index;
    while current > 0 {
        f /= base as f32;
        result += f * (current % base) as f32;
        current = (current as f32 / base as f32).floor() as i32;
    }
    result
}
/// Jitter phase count for a render/display dimension pair, as FSR answers
/// it (larp `dlss.rs`): 8 times the square of the dimension ratio,
/// truncated to an integer. Callers guarantee `render != 0`.
fn phase_count(render: u32, display: u32) -> i32 {
    (8.0f32 * (display as f32 / render as f32).powf(2.0)) as i32
}
/// Jitter offset for a frame `index` of `count` phases, as FSR answers it
/// (larp `dlss.rs`): the euclidean index within the cycle, plus one,
/// through the Halton sequences in bases 2 and 3, centred on zero.
/// Callers guarantee `count > 0`.
fn jitter_offset(index: i32, count: i32) -> (f32, f32) {
    let i = index.rem_euclid(count) + 1;
    (halton(i, 2) - 0.5, halton(i, 3) - 0.5)
}
fn header(m: &GuestMemory, p: u64) -> Option<(u64, u64)> {
    if p == 0 {
        return None;
    }
    Some((read64(m, p, 0)?, read64(m, p, 8)?))
}
/// Zero the two u64 words (total, aliasable) of an effect-memory-usage
/// output. A null pointer writes nothing, as in the SDK loader's fallback.
fn zero_memory_usage(m: &mut GuestMemory, p: u64) -> Option<()> {
    if p == 0 {
        return Some(());
    }
    m.write_u64(p, 0).ok()?;
    m.write_u64(p.checked_add(8)?, 0).ok()
}
fn put32(m: &mut GuestMemory, p: u64, v: u32) -> Option<()> {
    if p == 0 {
        return Some(());
    }
    m.write_u32(p, v).ok()
}
fn outputs32(m: &mut GuestMemory, a: u64, x: u32, b: u64, y: u32) -> Option<()> {
    if a != 0 {
        m.validate_access(a, 4, "write").ok()?;
    }
    if b != 0 {
        m.validate_access(b, 4, "write").ok()?;
    }
    if a != 0 && b != 0 && a < b.checked_add(4)? && b < a.checked_add(4)? {
        return None;
    }
    put32(m, a, x)?;
    put32(m, b, y)?;
    Some(())
}
// Only public scalar descriptors. Platform-specific extensions are not
// interpreted, and a chained descriptor is not rejected: in the SDK loader
// the chain only routes a null-context query to a provider/device, and
// Xenora has none, so the answers below hold chained or not — the locally
// computed phase-count/jitter/memory answers read only the descriptor's
// own plain fields, as larp's local branch does.
// Query output pointers are validated before writes.
fn query(a: &Win64Args, m: &mut GuestMemory) -> Option<u64> {
    let d = a.rdx;
    let (ty, _next) = header(m, d)?;
    if a.rcx != 0 {
        // With-context path: the SDK loader requires a non-null context slot
        // and otherwise an associated provider. Xenora creates no context,
        // so a null/unreadable slot is PARAM and any other slot has no
        // provider; outputs stay untouched in both cases.
        return match m.read_u64(a.rcx) {
            Ok(0) | Err(_) => Some(PARAM),
            Ok(_) => Some(NO_PROVIDER),
        };
    }
    match ty {
        VERSIONS => {
            let create_type = read64(m, d, 16)?;
            let count = read64(m, d, 32)?;
            let effect = ((create_type & EFFECT_MASK) >> 16).wrapping_sub(1);
            if effect >= EFFECT_COUNT {
                if count != 0 {
                    m.write_u64(count, 0).ok()?;
                }
                return Some(PARAM);
            }
            // Either two-phase shape (count probe or capacity in): zero
            // providers are offered, so the count out is 0 and no
            // version/name entries are produced.
            if count != 0 {
                m.write_u64(count, 0).ok()?;
            }
            Some(OK)
        }
        RATIO => {
            // No local answer in larp either: its `query` has no arm for
            // 0x10002, so the descriptor falls through to its unknown-type
            // answer and the output pointer is never read or written. A
            // ratio is a provider table value, not descriptor arithmetic,
            // so none is invented here.
            Some(UNKNOWN)
        }
        RESOLUTION => {
            outputs32(m, read64(m, d, 32)?, 0, read64(m, d, 40)?, 0)?;
            Some(NO_PROVIDER)
        }
        PHASE_COUNT => {
            // Answered locally from the descriptor (larp `dlss.rs`):
            // render dimension at +0x10, display dimension at +0x14, the
            // count written as an i32 through the pointer at +0x18. The
            // title's temporal rendering needs the count even with no
            // provider, so it is computed, not declined.
            let render = read32(m, d, 16)?;
            let display = read32(m, d, 20)?;
            let out = read64(m, d, 24)?;
            if render == 0 || out == 0 {
                return Some(PARAM);
            }
            m.validate_access(out, 4, "write").ok()?;
            m.write_u32(out, phase_count(render, display) as u32).ok()?;
            Some(OK)
        }
        JITTER => {
            // Answered locally from the descriptor (larp `dlss.rs`):
            // phase index (i32) at +0x10, phase count (i32) at +0x14, and
            // the X/Y f32 outputs through the pointers at +0x18/+0x20.
            let index = read32(m, d, 16)? as i32;
            let count = read32(m, d, 20)? as i32;
            let x = read64(m, d, 24)?;
            let y = read64(m, d, 32)?;
            if count <= 0 || x == 0 || y == 0 {
                return Some(PARAM);
            }
            let (jx, jy) = jitter_offset(index, count);
            outputs32(m, x, jx.to_bits(), y, jy.to_bits())?;
            Some(OK)
        }
        GPU_MEMORY => {
            // Answered locally (larp `dlss.rs`): zero usage — total and
            // aliasable — through the pointer at +0x10. There is no
            // provider allocation to report, and the title may still
            // create its buffers against a zero requirement.
            let usage = read64(m, d, 16)?;
            if usage == 0 {
                return Some(PARAM);
            }
            m.validate_access(usage, 16, "write").ok()?;
            zero_memory_usage(m, usage)?;
            Some(OK)
        }
        GPU_MEMORY_V2 => {
            let usage = read64(m, d, 48)?;
            zero_memory_usage(m, usage)?;
            // The SDK fallback substitutes this code for V2 only when the
            // usage output pointer is present.
            Some(if usage == 0 {
                NO_PROVIDER
            } else {
                NO_SUPPORT_NEW_DESCTYPE
            })
        }
        _ => Some(NO_PROVIDER),
    }
}
fn create(a: &Win64Args, m: &mut GuestMemory) -> Option<u64> {
    if a.rcx == 0 || read64(m, a.rcx, 0)? != 0 {
        return Some(PARAM);
    }
    m.validate_access(a.rcx, 8, "write").ok()?;
    let (ty, _next) = header(m, a.rdx)?;
    if ty == 0 {
        return Some(UNKNOWN);
    }
    // No provider, so no allocation callbacks and no context is created.
    Some(NO_PROVIDER)
}
/// Bounded failure diagnostics: the first few failures and every power of
/// two thereafter (`n` is a post-increment call count, so 0 never logs).
fn log_budget(n: u64) -> bool {
    (1..=4).contains(&n) || n.is_power_of_two()
}

static CREATE_CALLS: AtomicU64 = AtomicU64::new(0);
static DISPATCH_CALLS: AtomicU64 = AtomicU64::new(0);

fn note_create_no_provider() {
    let n = CREATE_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if log_budget(n) {
        eprintln!(
            "[ffx-no-provider] ffxCreateContext call={n} hr={NO_PROVIDER} (no provider): Xenora has no FidelityFX provider and leaves the context slot untouched; a guest that keeps its FidelityFX path will dispatch into dropped calls (see module docs, larp #81 shape)"
        );
    }
}

fn note_dispatch_dropped() {
    let n = DISPATCH_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if log_budget(n) {
        eprintln!(
            "[ffx-no-provider] ffxDispatch call={n} dropped hr={PARAM}: no context exists in Xenora, so no upscaling is performed; output depending on this dispatch is not written"
        );
    }
}

pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(DLL, "ffxQuery", ServiceStatus::Partial, |a, _, m| {
        Ok(query(a, m).unwrap_or(PARAM))
    });
    registry.register_with_status(
        DLL,
        "ffxCreateContext",
        ServiceStatus::Partial,
        |a, _, m| {
            let code = create(a, m).unwrap_or(PARAM);
            if code == NO_PROVIDER {
                note_create_no_provider();
            }
            Ok(code)
        },
    );
    // Creation cannot succeed in this bounded environment. Every supplied
    // context is invalid; never report destruction or dispatch success.
    registry.register_with_status(
        DLL,
        "ffxDestroyContext",
        ServiceStatus::Partial,
        |a, _, m| {
            let _ = read64(m, a.rcx, 0);
            Ok(PARAM)
        },
    );
    registry.register_with_status(DLL, "ffxDispatch", ServiceStatus::Partial, |a, _, m| {
        let _ = (read64(m, a.rcx, 0), header(m, a.rdx));
        note_dispatch_dropped();
        Ok(PARAM)
    });
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_provider_log_budget_is_bounded() {
        // Post-increment counts: the first four failures always say, then
        // only powers of two, so a per-frame dispatch loop cannot flood.
        assert!(!log_budget(0));
        for n in 1..=4 {
            assert!(log_budget(n), "{n}");
        }
        for n in [5u64, 6, 7, 9, 15, 17] {
            assert!(!log_budget(n), "{n}");
        }
        for n in [8u64, 16, 1024] {
            assert!(log_budget(n), "{n}");
        }
    }
    fn guest() -> GuestMemory {
        use crate::memory::MemoryPermissions;
        let mut m = GuestMemory::new();
        m.map_region(0x1_0000, 0x1000, MemoryPermissions::READ_WRITE)
            .unwrap();
        m
    }
    fn args(rcx: u64, rdx: u64) -> Win64Args {
        Win64Args {
            rcx,
            rdx,
            r8: 0,
            r9: 0,
            rsp: 0,
        }
    }
    const DESC: u64 = 0x1_0000;
    const OUT: u64 = 0x1_0100;
    #[test]
    fn halton_matches_fsr_radical_inverse() {
        assert_eq!(halton(1, 2), 0.5);
        assert_eq!(halton(2, 2), 0.25);
        assert_eq!(halton(3, 2), 0.75);
        assert_eq!(halton(8, 2), 0.0625);
        for (actual, expected) in [
            (halton(1, 3), 1.0 / 3.0),
            (halton(2, 3), 2.0 / 3.0),
            (halton(3, 3), 1.0 / 9.0),
            (halton(8, 3), 8.0 / 9.0),
        ] {
            assert!((actual - expected).abs() < 1e-6, "{actual} vs {expected}");
        }
    }
    #[test]
    fn phase_count_and_jitter_formulas_follow_fsr() {
        // 8 * (display/render)^2, truncated: 8*4, 8*1, 8*0.25, 8*(2/3)^2.
        assert_eq!(phase_count(960, 1920), 32);
        assert_eq!(phase_count(1920, 1920), 8);
        assert_eq!(phase_count(1920, 960), 2);
        assert_eq!(phase_count(3, 2), 3);
        // Index within the cycle plus one, Halton minus a half.
        let (x, y) = jitter_offset(0, 8);
        assert_eq!(x, 0.0);
        assert!((y - (-1.0 / 6.0)).abs() < 1e-6, "{y}");
        let (x, y) = jitter_offset(1, 8);
        assert_eq!(x, -0.25);
        assert!((y - (1.0 / 6.0)).abs() < 1e-6, "{y}");
        // A negative index wraps euclideanly: -1 of 8 is phase 7, i = 8.
        let (x, y) = jitter_offset(-1, 8);
        assert_eq!(x, -0.4375);
        assert!((y - (8.0 / 9.0 - 0.5)).abs() < 1e-6, "{y}");
    }
    #[test]
    fn phase_count_query_answers_locally_without_a_provider() {
        let mut m = guest();
        m.write_u64(DESC, PHASE_COUNT).unwrap();
        m.write_u32(DESC + 16, 960).unwrap();
        m.write_u32(DESC + 20, 1920).unwrap();
        m.write_u64(DESC + 24, OUT).unwrap();
        m.write_u32(OUT, 77).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(OK));
        assert_eq!(m.read_u32(OUT).unwrap() as i32, 32);
        // Zero render dimension is PARAM and writes nothing.
        m.write_u32(DESC + 16, 0).unwrap();
        m.write_u32(OUT, 77).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(PARAM));
        assert_eq!(m.read_u32(OUT).unwrap(), 77);
        // A null output pointer is PARAM.
        m.write_u32(DESC + 16, 960).unwrap();
        m.write_u64(DESC + 24, 0).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(PARAM));
    }
    #[test]
    fn jitter_query_answers_locally_without_a_provider() {
        let mut m = guest();
        m.write_u64(DESC, JITTER).unwrap();
        m.write_u32(DESC + 16, 0).unwrap();
        m.write_u32(DESC + 20, 8).unwrap();
        m.write_u64(DESC + 24, OUT).unwrap();
        m.write_u64(DESC + 32, OUT + 8).unwrap();
        m.write_u32(OUT, 77).unwrap();
        m.write_u32(OUT + 8, 77).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(OK));
        assert_eq!(f32::from_bits(m.read_u32(OUT).unwrap()), 0.0);
        let y = f32::from_bits(m.read_u32(OUT + 8).unwrap());
        assert!((y - (-1.0 / 6.0)).abs() < 1e-6, "{y}");
        // A non-positive phase count is PARAM and writes nothing.
        m.write_u32(DESC + 20, 0).unwrap();
        m.write_u32(OUT, 77).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(PARAM));
        assert_eq!(m.read_u32(OUT).unwrap(), 77);
        // A null Y output is PARAM and writes nothing to X either.
        m.write_u32(DESC + 20, 8).unwrap();
        m.write_u64(DESC + 32, 0).unwrap();
        m.write_u32(OUT, 77).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(PARAM));
        assert_eq!(m.read_u32(OUT).unwrap(), 77);
    }
    #[test]
    fn gpu_memory_query_reports_zero_usage_locally() {
        let mut m = guest();
        m.write_u64(DESC, GPU_MEMORY).unwrap();
        m.write_u64(DESC + 16, OUT).unwrap();
        m.write_u64(OUT, 9).unwrap();
        m.write_u64(OUT + 8, 9).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(OK));
        assert_eq!(m.read_u64(OUT).unwrap(), 0);
        assert_eq!(m.read_u64(OUT + 8).unwrap(), 0);
        // A null usage pointer is PARAM, as in larp's local branch.
        m.write_u64(DESC + 16, 0).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(PARAM));
    }
    #[test]
    fn ratio_query_has_no_local_answer() {
        // Larp's local branch has no 0x10002 arm: UNKNOWN, output untouched.
        let mut m = guest();
        m.write_u64(DESC, RATIO).unwrap();
        m.write_u32(DESC + 16, 1).unwrap();
        m.write_u64(DESC + 24, OUT).unwrap();
        m.write_u32(OUT, 77).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(UNKNOWN));
        assert_eq!(m.read_u32(OUT).unwrap(), 77);
    }
    #[test]
    fn with_context_handling_and_versions_are_preserved() {
        let mut m = guest();
        let ctx = OUT + 64;
        // GET_VERSIONS still answers OK with count 0 and no provider.
        m.write_u64(DESC, VERSIONS).unwrap();
        m.write_u64(DESC + 16, 0x1_0000).unwrap();
        m.write_u64(DESC + 32, OUT).unwrap();
        m.write_u64(OUT, 12).unwrap();
        assert_eq!(query(&args(0, DESC), &mut m), Some(OK));
        assert_eq!(m.read_u64(OUT).unwrap(), 0);
        // The locally answered queries do not bypass the context contract:
        // a null context slot is PARAM, a non-null slot has no provider,
        // and outputs stay untouched in both cases.
        m.write_u64(DESC, PHASE_COUNT).unwrap();
        m.write_u64(OUT, 77).unwrap();
        m.write_u64(ctx, 0).unwrap();
        assert_eq!(query(&args(ctx, DESC), &mut m), Some(PARAM));
        assert_eq!(m.read_u64(OUT).unwrap(), 77);
        m.write_u64(ctx, 0xdead_0000).unwrap();
        assert_eq!(query(&args(ctx, DESC), &mut m), Some(NO_PROVIDER));
        assert_eq!(m.read_u64(OUT).unwrap(), 77);
    }
    #[test]
    fn versions_effect_ids_follow_the_sdk_loader() {
        // The SDK loader maps the create-desc effect id to a zero-based
        // index and rejects it when it falls outside its effect count;
        // zero (the general id) underflows to invalid.
        let effect = |create_type: u64| ((create_type & EFFECT_MASK) >> 16).wrapping_sub(1);
        assert_eq!(effect(0x0001_0000), 0); // upscale
        assert_eq!(effect(0x0002_0000), 1); // frame generation
        assert!(effect(0) >= EFFECT_COUNT);
        assert!(effect(0x0007_0000) >= EFFECT_COUNT);
    }
}
