// Differential tests: the table-dispatched decoder must return exactly the
// same instruction, byte length or error as the frozen linear-chain
// reference (`lib_parts/reference.rs`) for every input.
//
// The sweep is exhaustive over the primary opcode (all 64 encoding families)
// and systematic over the operand fields that select forms: every 9-bit SRC0
// selector, every 8-bit opcode field, every 10-bit VOP3 opcode, each with
// several second and third words. Random words and every checked-in gfx1030
// fixture stream close the gaps between the structured patterns.

#[cfg(test)]
mod differential {
    use crate::reference::decode_gfx1030_reference;
    use crate::{decode, Architecture, DecodeErrorKind};

    fn check_at(first: u32, tail: &[u32], offset: usize) {
        let mut bytes = first.to_le_bytes().to_vec();
        for word in tail {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        let dispatched = crate::decode_gfx1030(&bytes, offset);
        let reference = decode_gfx1030_reference(&bytes, offset);
        assert_eq!(
            dispatched,
            reference,
            "first={first:#010x} tail={tail:x?} offset={offset} len={}",
            bytes.len()
        );
    }

    fn check(first: u32, tail: &[u32]) {
        check_at(first, tail, 0);
    }

    /// Operand words covering the interesting selector classes: zero, inline
    /// zero, a literal selector, a VGPR, all-ones and a DPP control word.
    const TAILS: &[&[u32]] = &[
        &[],
        &[0],
        &[0xffff_ffff],
        &[128 | (128 << 9) | (128 << 18)],
        &[255 | (255 << 9) | (255 << 18), 0x1234_5678],
        &[0x0000_0201, 0x0000_0403],
    ];

    #[test]
    fn dispatch_matches_reference_over_every_primary_opcode() {
        for family in 0..64u32 {
            let base = family << 26;
            // Every SRC0/SSRC0 selector with several operand words.
            for selector in 0..512u32 {
                for tail in TAILS {
                    check(base | selector, tail);
                }
            }
            // Every 8-bit opcode field in the two common positions.
            for opcode in 0..256u32 {
                for tail in TAILS {
                    check(base | (opcode << 9), tail);
                    check(base | (opcode << 17), tail);
                }
            }
            // Every 10-bit VOP3 opcode field.
            for opcode in 0..1024u32 {
                check(base | (opcode << 16), &[0x0000_0201]);
                check(base | (opcode << 16), &[0xffff_ffff, 0xffff_ffff]);
            }
        }
    }

    /// Every 32-bit constant in the reference source, with its operand
    /// fields and single bits varied. Each guard's value bits are therefore
    /// exercised together with the neighbouring fields they combine with.
    #[test]
    fn dispatch_matches_reference_around_every_source_constant() {
        let mut seeds = Vec::new();
        let text = include_str!("reference.rs");
        let mut rest = text;
        while let Some(start) = rest.find("0x") {
            rest = &rest[start + 2..];
            let end = rest
                .find(|c: char| !(c.is_ascii_hexdigit() || c == '_'))
                .unwrap_or(rest.len());
            let digits: String = rest[..end].chars().filter(|c| *c != '_').collect();
            if let Ok(value) = u64::from_str_radix(&digits, 16)
                && let Ok(value) = u32::try_from(value)
            {
                seeds.push(value);
            }
            rest = &rest[end..];
        }
        seeds.sort_unstable();
        seeds.dedup();
        assert!(seeds.len() > 100, "expected many source constants, found {}", seeds.len());
        for seed in seeds {
            for tail in [&[][..], &[0], &[0xffff_ffff, 0x1234_5678]] {
                check(seed, tail);
            }
            // Each single bit flipped.
            for bit in 0..32 {
                check(seed ^ (1 << bit), &[0x0000_0201]);
            }
            // Every SRC0 selector and every 8-bit field in the next position.
            for selector in 0..512u32 {
                check((seed & !0x1ff) | selector, &[0x0000_0201]);
            }
            for field in 0..256u32 {
                check((seed & !(0xff << 9)) | (field << 9), &[0]);
            }
        }
    }

    #[test]
    fn dispatch_matches_reference_on_random_words() {
        // xorshift32: deterministic, no external crates.
        let mut state = 0x1234_5678u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let iterations = if cfg!(debug_assertions) {
            100_000
        } else {
            2_000_000
        };
        for _ in 0..iterations {
            let first = next();
            let second = next();
            let third = next();
            check(first, &[second, third]);
        }
    }

    #[test]
    fn dispatch_matches_reference_on_fixtures() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/rdna2");
        let mut paths: Vec<_> = std::fs::read_dir(&root)
            .expect("fixture directory")
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                (path.extension()? == "bin").then_some(path)
            })
            .collect();
        paths.sort();
        assert!(!paths.is_empty(), "no fixture binaries under {}", root.display());
        for path in paths {
            let bytes = std::fs::read(&path).expect("fixture");
            let dispatched = decode(Architecture::Gfx1030, &bytes);
            let reference = decode_reference_stream(&bytes);
            assert_eq!(
                dispatched,
                reference,
                "fixture {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
        }
    }

    /// Replays the reference decoder over a stream exactly as `decode` does.
    fn decode_reference_stream(
        bytes: &[u8],
    ) -> Result<Vec<crate::DecodedInstruction>, crate::DecodeError> {
        let mut result = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let rest = &bytes[offset..];
            let (instruction, byte_len) = decode_gfx1030_reference(rest, offset)
                .map_err(|kind| crate::DecodeError { offset, kind })?;
            result.push(crate::DecodedInstruction {
                offset,
                byte_len,
                instruction,
            });
            offset += usize::from(byte_len);
        }
        for decoded in &result {
            if let Some(target) = decoded.branch_target()
                && result
                    .binary_search_by_key(&target, |item| item.offset)
                    .is_err()
            {
                return Err(crate::DecodeError {
                    offset: decoded.offset,
                    kind: DecodeErrorKind::InvalidBranchTarget { target },
                });
            }
        }
        Ok(result)
    }
}
