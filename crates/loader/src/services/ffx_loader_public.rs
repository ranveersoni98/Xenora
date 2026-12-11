// SPDX-License-Identifier: GPL-3.0-or-later
//! Public FidelityFX loader ABI, restricted to provider discovery and pure
//! upscaler queries. The public Xbox-GDK-Samples AMD_FSR sample uses the same
//! ffxFunctions table for amd_fidelityfx_loader_xbox.dll and the PC loader.
//! No effect provider is available: creation reports NO_PROVIDER; invalid
//! context operations fail. No GPU work or fabricated context handles.
//!
//! Larp issue #81 taxonomy, applied to Xenora: a title that stays on its
//! FidelityFX/FSR path (its own mode 7) while creation fails here dispatches
//! against a context that was never made, so every dispatch is dropped and
//! the scene the upscaler would write stays unwritten. Whether the guest
//! falls back to its own upscaler (larp's mode 7 -> 6 TAA2 rewrite is larp's
//! detour of guest code; Xenora does not rewrite guest picks) is the guest's
//! decision. The bounded `[ffx-no-provider]` lines below exist so that shape
//! is distinguishable in a log from unrelated black frames; they change no
//! guest-visible result.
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
const MAX_DIM: u32 = 32768;

fn read32(m: &GuestMemory, p: u64, o: u64) -> Option<u32> {
    m.read_u32(p.checked_add(o)?).ok()
}
fn read64(m: &GuestMemory, p: u64, o: u64) -> Option<u64> {
    m.read_u64(p.checked_add(o)?).ok()
}
fn header(m: &GuestMemory, p: u64) -> Option<(u64, u64)> {
    if p == 0 {
        return None;
    }
    Some((read64(m, p, 0)?, read64(m, p, 8)?))
}
fn ratio(q: u32) -> Option<f32> {
    [1.0, 1.5, 1.7, 2.0, 3.0].get(q as usize).copied()
}
fn dimension(n: u32) -> bool {
    n > 0 && n <= MAX_DIM
}
fn resolution(w: u32, h: u32, q: u32) -> Option<(u32, u32)> {
    if !dimension(w) || !dimension(h) {
        return None;
    }
    let r = ratio(q)?;
    let out = ((w as f32 / r) as u32, (h as f32 / r) as u32);
    if out.0 == 0 || out.1 == 0 {
        None
    } else {
        Some(out)
    }
}
fn phase_count(render: u32, display: u32) -> Option<u32> {
    if !dimension(render) || !dimension(display) || render > display {
        return None;
    }
    let r = display as f32 / render as f32;
    let n = 8.0 * r * r;
    if n >= i32::MAX as f32 {
        None
    } else {
        Some(n as u32)
    }
}
fn radical(mut i: u32, base: u32) -> f32 {
    let mut factor = 1.0f32;
    let mut value = 0.0f32;
    while i != 0 {
        factor /= base as f32;
        value += factor * (i % base) as f32;
        i /= base;
    }
    value
}
fn jitter(index: i32, count: i32) -> Option<(f32, f32)> {
    if index < 0 || count <= 0 {
        return None;
    }
    let i = (index % count) as u32 + 1;
    Some((radical(i, 2) - 0.5, radical(i, 3) - 0.5))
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
// Only unchained, public scalar descriptors. Platform-specific extensions
// are not interpreted. Query output pointers are validated before writes.
fn query(a: &Win64Args, m: &mut GuestMemory) -> Option<u64> {
    if a.rcx != 0 {
        return Some(PARAM);
    }
    let d = a.rdx;
    let (ty, next) = header(m, d)?;
    if next != 0 {
        return Some(UNKNOWN);
    }
    match ty {
        VERSIONS => {
            let _effect = read64(m, d, 16)?;
            let _device = read64(m, d, 24)?;
            let count = read64(m, d, 32)?;
            let _ids = read64(m, d, 40)?;
            let _names = read64(m, d, 48)?;
            if count == 0 {
                return Some(PARAM);
            }
            m.read_u64(count).ok()?;
            m.write_u64(count, 0).ok()?; // no providers; no version/name entries are produced
        }
        RATIO => {
            let q = read32(m, d, 16)?;
            let p = read64(m, d, 24)?;
            put32(m, p, ratio(q)?.to_bits())?;
        }
        RESOLUTION => {
            let (w, h) = resolution(read32(m, d, 16)?, read32(m, d, 20)?, read32(m, d, 24)?)?;
            let a = read64(m, d, 32)?;
            let b = read64(m, d, 40)?;
            outputs32(m, a, w, b, h)?;
        }
        PHASE_COUNT => {
            let n = phase_count(read32(m, d, 16)?, read32(m, d, 20)?)?;
            let p = read64(m, d, 24)?;
            put32(m, p, n)?;
        }
        JITTER => {
            let (x, y) = jitter(read32(m, d, 16)? as i32, read32(m, d, 20)? as i32)?;
            let a = read64(m, d, 24)?;
            let b = read64(m, d, 32)?;
            outputs32(m, a, x.to_bits(), b, y.to_bits())?;
        }
        _ => return Some(NO_PROVIDER),
    }
    Some(OK)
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
    fn wave24_quality_modes() {
        assert_eq!(ratio(0), Some(1.0));
        assert_eq!(ratio(1), Some(1.5));
        assert_eq!(ratio(2), Some(1.7));
        assert_eq!(ratio(3), Some(2.0));
        assert_eq!(ratio(4), Some(3.0));
        assert_eq!(ratio(5), None);
    }
    #[test]
    fn wave24_render_resolution() {
        assert_eq!(resolution(3840, 2160, 1), Some((2560, 1440)));
        assert_eq!(resolution(1920, 1080, 3), Some((960, 540)));
        assert_eq!(resolution(0, 1080, 1), None);
        assert_eq!(resolution(1, 1, 4), None);
    }
    #[test]
    fn wave24_phase_count() {
        assert_eq!(phase_count(1920, 1920), Some(8));
        assert_eq!(phase_count(960, 1920), Some(32));
        assert_eq!(phase_count(0, 1920), None);
        assert_eq!(phase_count(1920, 960), None);
    }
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
    fn wave24_jitter_sequence() {
        let (x, y) = jitter(0, 8).unwrap();
        assert_eq!(x, 0.0);
        assert!((y + 1.0 / 6.0).abs() < 1e-6);
        assert_eq!(jitter(0, 8), jitter(8, 8));
        assert_eq!(jitter(-1, 8), None);
        assert_eq!(jitter(0, 0), None);
    }
}
