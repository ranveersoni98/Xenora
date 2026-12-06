// SPDX-License-Identifier: GPL-3.0-or-later
//! Small independently authored subset of the XG layout suggestion interface.
//! Only the authored linear subset is supported: automatic selection for
//! plain 1D, and explicit linear 2D. Unknown 2D tiling remains unsupported.
use crate::imports::{ImportRegistry, ServiceStatus};
use crate::memory::GuestMemory;

const POINTER: u64 = 0x80004003;
const INVALID: u64 = 0x80070057;
const UNSUPPORTED: u64 = 0x80004001;
const LINEAR_X: u32 = 0x100;
const SWIZZLE_256B_S: u32 = 0x101;
const SWIZZLE_4KB_S: u32 = 0x105;
const SWIZZLE_64KB_S: u32 = 0x109;
// Documented D3D12 resource usage flags that do not alter standard-swizzle or
// linear layout. Unknown Xbox flags such as 0x300000 remain explicitly rejected.
const SUPPORTED_RESOURCE_FLAGS: u32 = 0x1 | 0x4 | 0x8 | 0x20;
const DESC_BYTES: usize = 56;

fn u16_at(b: &[u8; DESC_BYTES], offset: usize) -> u16 {
    u16::from_le_bytes(b[offset..offset + 2].try_into().unwrap())
}
fn u32_at(b: &[u8; DESC_BYTES], offset: usize) -> u32 {
    u32::from_le_bytes(b[offset..offset + 4].try_into().unwrap())
}
fn u64_at(b: &[u8; DESC_BYTES], offset: usize) -> u64 {
    u64::from_le_bytes(b[offset..offset + 8].try_into().unwrap())
}
#[cfg(test)]
fn suggest(b: &[u8; DESC_BYTES], flags: u32) -> Result<u32, u64> {
    suggest_with_policy(b, flags, false)
}

fn suggest_with_policy(
    b: &[u8; DESC_BYTES],
    flags: u32,
    automatic: bool,
) -> Result<u32, u64> {
    if flags != 0 {
        return Err(UNSUPPORTED);
    }
    let dim = u32_at(b, 0);
    let layout = u32_at(b, 44);
    // Experimental host layout policy, not an Xbox hardware contract.
    if automatic && dim == 3 && layout == 0
        && u32_at(b, 48) == 0
        && u64_at(b, 8) == 0
        && u16_at(b, 28) == 1
        && u16_at(b, 30) == 1
        && u32_at(b, 36) == 1
        && u32_at(b, 40) == 0
        && matches!(u32_at(b, 32), 28 | 61)
    {
        let mut best = None;
        for mode in [
            SWIZZLE_64KB_S,
            SWIZZLE_4KB_S,
            SWIZZLE_256B_S,
        ] {
            let mut candidate = *b;
            candidate[44..48].copy_from_slice(&mode.to_le_bytes());
            if super::xg_linear_computer::validate_descriptor(&candidate).is_err() {
                continue;
            }
            if let Some((size, _)) =
                super::xg_linear_computer::compute_surface_allocation(&candidate)
            {
                if best.is_none_or(|(previous, _)| size < previous) {
                    best = Some((size, mode));
                }
            }
        }
        return best.map(|(_, mode)| mode).ok_or(UNSUPPORTED);
    }
    let canonical = match (dim, layout) {
        (2, 0 | 1 | LINEAR_X) | (3, 1 | LINEAR_X) => LINEAR_X,
        (3, SWIZZLE_256B_S) => SWIZZLE_256B_S,
        (3, SWIZZLE_4KB_S) => SWIZZLE_4KB_S,
        (3, SWIZZLE_64KB_S) => SWIZZLE_64KB_S,
        _ => return Err(UNSUPPORTED),
    };
    // Use the same admission as the texture computer, without modifying caller data.
    let mut explicit = *b;
    explicit[44..48].copy_from_slice(&canonical.to_le_bytes());
    let _ = SUPPORTED_RESOURCE_FLAGS;
    super::xg_linear_computer::validate_descriptor(&explicit)
}
fn call(m: &mut GuestMemory, desc: u64, flags: u32, out: u64) -> u64 {
    if desc == 0 || out == 0 {
        return POINTER;
    }
    if desc.checked_add(DESC_BYTES as u64).is_none() || out.checked_add(4).is_none() {
        return INVALID;
    }
    let mut bytes = [0; DESC_BYTES];
    if m.read_bytes(desc, &mut bytes).is_err() || m.validate_access(out, 4, "write").is_err() {
        return INVALID;
    }
    // A caller may use its own descriptor Layout member as the output. Read
    // all input first and never modify output on failure.
    let trace = std::env::var_os("XENORA_XG_TRACE").is_some();
    let result = if flags == 0
        && super::xg_linear_computer::experimental_xg_enabled()
    {
        // PHOENIX_GRAPHICS_BATCH_V4
        match super::xg_linear_computer::phoenix_v4_surface_mode(&bytes) {
            Some(mode) => Ok(mode),
            None => suggest_with_policy(
        &bytes,
        flags,
        std::env::var_os("XENORA_EXPERIMENTAL_STANDARD_TILED_TEXTURES")
            .is_some_and(|v| v == "1"),
    ),
        }
    } else {
        suggest_with_policy(
        &bytes,
        flags,
        std::env::var_os("XENORA_EXPERIMENTAL_STANDARD_TILED_TEXTURES")
            .is_some_and(|v| v == "1"),
    )
    };
    if trace {
        eprintln!(
            "[XG] XGSuggestSwizzleMode dim={} align={} w={} h={} layers={} mips={} fmt={} samples={} layout={:#x} res_flags={:#x} call_flags={:#x} result={:x?}",
            u32_at(&bytes, 0),
            u64_at(&bytes, 8),
            u64_at(&bytes, 16),
            u32_at(&bytes, 24),
            u16_at(&bytes, 28),
            u16_at(&bytes, 30),
            u32_at(&bytes, 32),
            u32_at(&bytes, 36),
            u32_at(&bytes, 44),
            u32_at(&bytes, 48),
            flags,
            result
        );
    }
    match result {
        Ok(mode) => {
            if m.write_u32(out, mode).is_ok() {
                0
            } else {
                INVALID
            }
        }
        Err(hr) => hr,
    }
}
pub(super) fn register(registry: &mut ImportRegistry) {
    registry.register_with_status(
        "xg_xs.dll",
        "XGSuggestSwizzleMode",
        ServiceStatus::Partial,
        |a, _, m| Ok(call(m, a.rcx, a.rdx as u32, a.r8)),
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    fn descriptor() -> [u8; DESC_BYTES] {
        let mut b = [0; DESC_BYTES];
        b[..4].copy_from_slice(&2u32.to_le_bytes());
        b[16..24].copy_from_slice(&256u64.to_le_bytes());
        b[24..28].copy_from_slice(&1u32.to_le_bytes());
        b[28..30].copy_from_slice(&1u16.to_le_bytes());
        b[30..32].copy_from_slice(&9u16.to_le_bytes());
        b[32..36].copy_from_slice(&28u32.to_le_bytes());
        b[36..40].copy_from_slice(&1u32.to_le_bytes());
        b
    }
    #[test]
    fn phoenix_automatic_standard_swizzle() {
        let mut d = descriptor();
        d[..4].copy_from_slice(&3u32.to_le_bytes());
        d[24..28].copy_from_slice(&128u32.to_le_bytes());
        d[30..32].copy_from_slice(&1u16.to_le_bytes());
        d[32..36].copy_from_slice(&61u32.to_le_bytes());

        assert_eq!(suggest_with_policy(&d, 0, true), Ok(SWIZZLE_4KB_S));
        assert_eq!(suggest_with_policy(&d, 0, false), Err(UNSUPPORTED));

        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
        assert_eq!(suggest_with_policy(&d, 0, true), Err(UNSUPPORTED));
    }

    #[test]
    fn phoenix_xg_flag_matrix() {
        for flags in [0u32, 0x100000, 0x200000, 0x300000] {
            for alignment in [0u64, 4096, 65536] {
                for layout in [0u32, 0x100, 0x101, 0x105, 0x109] {
                    let mut d = [0u8; DESC_BYTES];

                    d[0..4].copy_from_slice(&3u32.to_le_bytes());
                    d[8..16].copy_from_slice(&alignment.to_le_bytes());
                    d[16..24].copy_from_slice(&256u64.to_le_bytes());
                    d[24..28].copy_from_slice(&128u32.to_le_bytes());
                    d[28..30].copy_from_slice(&1u16.to_le_bytes());
                    d[30..32].copy_from_slice(&1u16.to_le_bytes());
                    d[32..36].copy_from_slice(&61u32.to_le_bytes());
                    d[36..40].copy_from_slice(&1u32.to_le_bytes());
                    d[44..48].copy_from_slice(&layout.to_le_bytes());
                    d[48..52].copy_from_slice(&flags.to_le_bytes());

                    let suggestion = suggest_with_policy(&d, 0, true);

                    let allocation = suggestion.ok().and_then(|mode| {
                        let mut explicit = d;
                        explicit[44..48]
                            .copy_from_slice(&mode.to_le_bytes());

                        super::super::xg_linear_computer::
                            compute_surface_allocation(&explicit)
                    });

                    println!(
                        "[XG-MATRIX] flags={flags:#x} align={alignment} layout={layout:#x} suggestion={suggestion:x?} allocation={allocation:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn wave32_linear() {
        assert_eq!(suggest(&descriptor(), 0), Ok(LINEAR_X));
    }
    #[test]
    fn wave32_invalid_width() {
        let mut d = descriptor();
        d[16..24].fill(0);
        assert_eq!(suggest(&d, 0), Err(INVALID));
    }
    #[test]
    fn wave32_bad_mips() {
        let mut d = descriptor();
        d[30..32].copy_from_slice(&10u16.to_le_bytes());
        assert_eq!(suggest(&d, 0), Err(INVALID));
    }
    #[test]
    fn wave32_no_tiling_guess() {
        let mut d = descriptor();
        d[0] = 3;
        assert_eq!(suggest(&d, 0), Err(UNSUPPORTED));
        assert_eq!(suggest(&descriptor(), 1), Err(UNSUPPORTED));

        // Unknown Xbox resource flags (0x300000) remain explicitly unsupported.
        d[0] = 2;
        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
        assert_eq!(suggest(&d, 0), Err(UNSUPPORTED));
    }
    #[test]
    fn wave32_explicit_linear_2d_uses_computer_admission() {
        let mut d = descriptor();
        d[..4].copy_from_slice(&3u32.to_le_bytes());
        d[24..28].copy_from_slice(&128u32.to_le_bytes());
        d[32..36].copy_from_slice(&61u32.to_le_bytes());
        d[44..48].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(suggest(&d, 0), Ok(LINEAR_X));
        d[44..48].copy_from_slice(&LINEAR_X.to_le_bytes());
        assert_eq!(suggest(&d, 0), Ok(LINEAR_X));
        d[48..52].copy_from_slice(&0x300000u32.to_le_bytes());
        assert_eq!(suggest(&d, 0), Err(UNSUPPORTED));
        d[48..52].fill(0);
        d[44..48].fill(0);
        assert_eq!(suggest(&d, 0), Err(UNSUPPORTED));
    }
    #[test]
    fn wave32_reject_bc_and_multisampling() {
        let mut d = descriptor();
        d[32..36].copy_from_slice(&71u32.to_le_bytes());
        assert_eq!(suggest(&d, 0), Err(UNSUPPORTED));
        let mut d = descriptor();
        d[36..40].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(suggest(&d, 0), Err(UNSUPPORTED));
    }
}
