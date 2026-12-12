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
//! and the pure upscale queries decline NO_PROVIDER with their outputs
//! zero-filled (the loader's null-context fallback defaults), never
//! computed provider values. A chained backend descriptor only routes a
//! query to a provider in the SDK, so with none it changes no answer.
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
// Xenora has none, so the no-provider answers below hold chained or not.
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
            // Declined with the SDK fallback default (ratio 0.0), not a
            // computed provider ratio: no provider exists here.
            put32(m, read64(m, d, 24)?, 0)?;
            Some(NO_PROVIDER)
        }
        RESOLUTION => {
            outputs32(m, read64(m, d, 32)?, 0, read64(m, d, 40)?, 0)?;
            Some(NO_PROVIDER)
        }
        PHASE_COUNT => {
            put32(m, read64(m, d, 24)?, 0)?;
            Some(NO_PROVIDER)
        }
        JITTER => {
            outputs32(m, read64(m, d, 24)?, 0, read64(m, d, 32)?, 0)?;
            Some(NO_PROVIDER)
        }
        GPU_MEMORY => {
            zero_memory_usage(m, read64(m, d, 16)?)?;
            Some(NO_PROVIDER)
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
