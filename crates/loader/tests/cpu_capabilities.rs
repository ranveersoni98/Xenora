// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic policy tests derived from the public Intel SDM, volumes 1 (chapter
//! 13) and 2 (CPUID, XGETBV and XSETBV), and the Microsoft Learn
//! IsProcessorFeaturePresent parameter table.
//! https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html
//! https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-isprocessorfeaturepresent
//! The positive profiles are hypothetical accepted inputs, not evidence of
//! instruction implementation or acceptance in either execution engine.

use xenora_loader::cpu::capabilities::{
    CapabilityBits, CapabilityError, ExtendedStatePolicy, GuestCapabilities, XgetbvError,
};

const BASE_ECX: u32 = 0x00c0_2000;
const BASE_EDX: u32 = 0x0000_8110;
const BASE_LEAF7: u32 = 0x108;
const BASE_EXT_ECX: u32 = 0x21;
const BASE_EXT_EDX: u32 = 0x2800_0000;

const FPU: u32 = 1;
const MMX: u32 = 1 << 23;
const FXSR: u32 = 1 << 24;
const SSE: u32 = 1 << 25;
const SSE2: u32 = 1 << 26;
const XSAVE: u32 = 1 << 26;
const OSXSAVE: u32 = 1 << 27;
const AVX: u32 = 1 << 28;
const AVX2: u32 = 1 << 5;
const SSE3: u32 = 1;
const SSSE3: u32 = 1 << 9;
const SSE41: u32 = 1 << 19;
const SSE42: u32 = 1 << 20;

fn baseline_bits() -> CapabilityBits {
    CapabilityBits {
        leaf1_ecx: BASE_ECX,
        leaf1_edx: BASE_EDX,
        leaf7_ebx: BASE_LEAF7,
        ext1_ecx: BASE_EXT_ECX,
        ext1_edx: BASE_EXT_EDX,
    }
}

fn sse_bits() -> CapabilityBits {
    CapabilityBits {
        leaf1_ecx: BASE_ECX | SSE3 | SSSE3 | SSE41 | SSE42,
        leaf1_edx: BASE_EDX | FPU | MMX | FXSR | SSE | SSE2,
        ..baseline_bits()
    }
}

fn avx_bits() -> CapabilityBits {
    let mut bits = sse_bits();
    bits.leaf1_ecx |= XSAVE | OSXSAVE | AVX;
    bits.leaf7_ebx |= AVX2;
    bits
}

fn with_state(bits: CapabilityBits, supported: u64, enabled: u64) -> GuestCapabilities {
    GuestCapabilities::from_accepted(bits, Some(ExtendedStatePolicy { supported, enabled }))
        .expect("valid hypothetical accepted profile")
}

#[test]
fn production_baseline_preserves_fixed_feature_leaves() {
    let baseline = GuestCapabilities::baseline();
    assert_eq!(
        baseline.cpuid(0, 0),
        [
            7,
            u32::from_le_bytes(*b"Xeno"),
            u32::from_le_bytes(*b"uest"),
            u32::from_le_bytes(*b"ra g"),
        ]
    );
    let leaf1 = baseline.cpuid(1, 0);
    assert_eq!((leaf1[2], leaf1[3]), (BASE_ECX, BASE_EDX));
    assert_eq!(baseline.cpuid(7, 0), [0, BASE_LEAF7, 0, 0]);
    assert_eq!(baseline.cpuid(7, 1), [0; 4]);
    assert_eq!(
        baseline.cpuid(0x8000_0001, 0)[2..],
        [BASE_EXT_ECX, BASE_EXT_EDX]
    );
    for subleaf in 0..=3 {
        assert_eq!(baseline.cpuid(0xd, subleaf), [0; 4]);
    }
    for index in [0, 1, u32::MAX] {
        assert!(matches!(
            baseline.xgetbv(index),
            Err(XgetbvError::Unavailable)
        ));
    }

    // CX8, TSC, CMPXCHG16B and BMI2 are already advertised by old CPUID.
    // PF60 is documented by the current public Microsoft feature table
    // (Windows SDK 26100); this new model derives it from leaf 7 bit 8.
    for feature in [2, 8, 14, 60] {
        assert!(baseline.processor_feature_present(feature), "PF {feature}");
    }
    // SSE/SSE2 through AVX2, AVX512F and ARM-only features remain absent.
    for feature in [6, 10, 12, 13, 17, 36, 37, 38, 39, 40, 41, 29, u32::MAX] {
        assert!(!baseline.processor_feature_present(feature), "PF {feature}");
    }
}

#[test]
fn hypothetical_x87_and_mmx_without_xsave() {
    for mmx in [0, MMX] {
        let caps = GuestCapabilities::from_accepted(
            CapabilityBits {
                leaf1_edx: BASE_EDX | FPU | mmx,
                ..baseline_bits()
            },
            None,
        )
        .expect("x87 and MMX profile");
        assert_eq!(caps.cpuid(1, 0)[3], BASE_EDX | FPU | mmx);
        assert_eq!(caps.processor_feature_present(3), mmx != 0);
        assert!(!caps.processor_feature_present(6));
        assert!(!caps.processor_feature_present(17));
        assert!(matches!(caps.xgetbv(0), Err(XgetbvError::Unavailable)));
    }
}

#[test]
fn hypothetical_sse_profile_requires_no_extended_state() {
    // Xenora requires a broader accepted instruction chain for advertising AVX,
    // including legacy MMX forms of SSSE3. This is a policy prerequisite.
    let caps = GuestCapabilities::from_accepted(sse_bits(), None).expect("SSE profile");
    assert_eq!(caps.cpuid(0, 0)[0], 7);
    assert_eq!(
        caps.cpuid(1, 0)[2..],
        [
            BASE_ECX | SSE3 | SSSE3 | SSE41 | SSE42,
            BASE_EDX | FPU | MMX | FXSR | SSE | SSE2
        ]
    );
    for feature in [3, 6, 10, 13, 36, 37, 38] {
        assert!(caps.processor_feature_present(feature), "PF {feature}");
    }
    for feature in [17, 39, 40, 41] {
        assert!(!caps.processor_feature_present(feature), "PF {feature}");
    }
    assert!(matches!(caps.xgetbv(0), Err(XgetbvError::Unavailable)));
}

#[test]
fn hypothetical_xsave_without_avx_has_legacy_region_and_header() {
    let mut bits = sse_bits();
    bits.leaf1_ecx |= XSAVE | OSXSAVE;
    // Intel mandates XCR0 bit 0, but SSE instructions remain independently
    // executable when XCR0 bit 1 is clear. 512-byte legacy area + 64-byte header.
    for enabled in [1, 3] {
        let caps = with_state(bits, 3, enabled);
        assert_eq!(caps.cpuid(0, 0)[0], 0xd);
        assert_eq!(caps.cpuid(0xd, 0), [3, 576, 576, 0]);
        assert_eq!(caps.cpuid(0xd, 1), [0; 4]);
        assert_eq!(caps.cpuid(0xd, 2), [0; 4]);
        assert_eq!(caps.xgetbv(0).ok(), Some(enabled));
        assert!(caps.processor_feature_present(17));
        assert!(caps.processor_feature_present(6));
        assert!(!caps.processor_feature_present(39));
        assert!(!caps.processor_feature_present(40));
    }
}

#[test]
fn avx_cpuid_support_is_distinct_from_os_usable_avx() {
    // 16 YMM upper halves of 128 bits give the 256-byte state extension.
    // CPUID.0D.0:EBX sizes enabled state; ECX sizes all supported state.
    for (enabled, enabled_size, avx_usable) in [(1, 576, false), (3, 576, false), (7, 832, true)] {
        let caps = with_state(avx_bits(), 7, enabled);
        assert_eq!(caps.cpuid(0, 0)[0], 0xd);
        assert_eq!(
            caps.cpuid(1, 0)[2],
            BASE_ECX | SSE3 | SSSE3 | SSE41 | SSE42 | XSAVE | OSXSAVE | AVX
        );
        assert_eq!(caps.cpuid(7, 0), [0, BASE_LEAF7 | AVX2, 0, 0]);
        assert_eq!(caps.cpuid(0xd, 0), [7, enabled_size, 832, 0]);
        assert_eq!(caps.cpuid(0xd, 1), [0; 4]);
        assert_eq!(caps.cpuid(0xd, 2), [256, 576, 0, 0]);
        for subleaf in [3, 5, 63, u32::MAX] {
            assert_eq!(caps.cpuid(0xd, subleaf), [0; 4]);
        }
        assert_eq!(caps.xgetbv(0).ok(), Some(enabled));
        for index in [1, 2, u32::MAX] {
            assert!(matches!(caps.xgetbv(index), Err(XgetbvError::InvalidIndex)));
        }
        assert!(caps.processor_feature_present(17));
        assert_eq!(caps.processor_feature_present(39), avx_usable);
        assert_eq!(caps.processor_feature_present(40), avx_usable);
        assert!(!caps.processor_feature_present(41));
    }
}

#[test]
fn xsave_enumeration_alone_does_not_enable_xgetbv_or_os_usable_avx() {
    let mut bits = avx_bits();
    bits.leaf1_ecx &= !OSXSAVE;
    let caps = with_state(bits, 7, 7);
    assert_eq!(caps.cpuid(0, 0)[0], 0xd);
    assert_eq!(caps.cpuid(0xd, 0), [7, 832, 832, 0]);
    assert_eq!(caps.cpuid(1, 0)[2] & (XSAVE | OSXSAVE | AVX), XSAVE | AVX);
    for index in [0, 1, u32::MAX] {
        assert!(matches!(caps.xgetbv(index), Err(XgetbvError::Unavailable)));
    }
    // Microsoft's PF_XSAVE_ENABLED description mentions XSAVE/XRSTOR.
    // This guest conservatively requires OS permission as well.
    for feature in [17, 39, 40] {
        assert!(!caps.processor_feature_present(feature), "PF {feature}");
    }
}

#[test]
fn unsupported_feature_bits_are_rejected() {
    for bits in [
        CapabilityBits {
            leaf1_ecx: BASE_ECX | (1 << 30),
            ..baseline_bits()
        }, // RDRAND
        CapabilityBits {
            leaf1_edx: BASE_EDX | (1 << 9),
            ..baseline_bits()
        }, // APIC
        CapabilityBits {
            leaf7_ebx: BASE_LEAF7 | (1 << 16),
            ..baseline_bits()
        }, // AVX512F
        CapabilityBits {
            ext1_ecx: BASE_EXT_ECX | (1 << 6),
            ..baseline_bits()
        }, // SSE4A
        CapabilityBits {
            ext1_edx: BASE_EXT_EDX | (1 << 31),
            ..baseline_bits()
        }, // 3DNow
    ] {
        assert!(matches!(
            GuestCapabilities::from_accepted(bits, None),
            Err(CapabilityError::UnsupportedBits)
        ));
    }
}

#[test]
fn impossible_feature_combinations_are_rejected() {
    // CPUID.OSXSAVE requires XSAVE; AVX2 requires AVX. The policy also
    // requires a real extended-state descriptor whenever XSAVE is advertised.
    let mut missing_mmx = sse_bits();
    missing_mmx.leaf1_edx &= !MMX;
    let mut missing_sse2 = sse_bits();
    missing_sse2.leaf1_edx &= !SSE2;
    let combinations = [
        missing_mmx,
        missing_sse2,
        CapabilityBits {
            leaf1_edx: BASE_EDX | MMX,
            ..baseline_bits()
        },
        CapabilityBits {
            leaf1_ecx: BASE_ECX | OSXSAVE,
            ..baseline_bits()
        },
        CapabilityBits {
            leaf7_ebx: BASE_LEAF7 | AVX2,
            ..baseline_bits()
        },
        CapabilityBits {
            leaf1_ecx: BASE_ECX | XSAVE,
            ..baseline_bits()
        },
    ];
    for bits in combinations {
        assert!(matches!(
            GuestCapabilities::from_accepted(bits, None),
            Err(CapabilityError::InconsistentFeature)
        ));
    }
}

#[test]
fn invalid_extended_state_masks_are_rejected() {
    // XSAVE hardware supports both x87 and SSE state even when enabled=1.
    let mut only_xsave = sse_bits();
    only_xsave.leaf1_ecx |= XSAVE | OSXSAVE;
    assert!(matches!(
        GuestCapabilities::from_accepted(
            only_xsave,
            Some(ExtendedStatePolicy {
                supported: 1,
                enabled: 1
            })
        ),
        Err(CapabilityError::InvalidXcr0)
    ));

    // XCR0 must contain x87, AVX state requires SSE state, and enabled state
    // cannot exceed supported state. AVX-512 and future high bits are outside
    // the accepted state model.
    for (supported, enabled) in [(7, 0), (7, 2), (7, 5), (3, 7), (7, 15), (7, 1 << 40 | 1)] {
        assert!(matches!(
            GuestCapabilities::from_accepted(
                avx_bits(),
                Some(ExtendedStatePolicy { supported, enabled })
            ),
            Err(CapabilityError::InvalidXcr0)
        ));
    }
}

#[test]
fn bmi2_feature_query_tracks_accepted_leaf7_bit() {
    let mut bits = baseline_bits();
    bits.leaf7_ebx &= !(1 << 8);
    let without = GuestCapabilities::from_accepted(bits, None).unwrap();
    assert_eq!(without.cpuid(7, 0)[1] & (1 << 8), 0);
    assert!(!without.processor_feature_present(60));
    bits.leaf7_ebx |= 1 << 8;
    let with = GuestCapabilities::from_accepted(bits, None).unwrap();
    assert!(with.processor_feature_present(60));
}

#[test]
fn supported_component_mask_matches_hardware_feature_subset() {
    let mut bits = sse_bits();
    bits.leaf1_ecx |= XSAVE;
    assert_eq!(
        GuestCapabilities::from_accepted(
            bits,
            Some(ExtendedStatePolicy {
                supported: 7,
                enabled: 1
            })
        ),
        Err(CapabilityError::InconsistentFeature)
    );
    let bits = avx_bits();
    assert_eq!(
        GuestCapabilities::from_accepted(
            bits,
            Some(ExtendedStatePolicy {
                supported: 3,
                enabled: 3
            })
        ),
        Err(CapabilityError::InconsistentFeature)
    );
    let no_sse = CapabilityBits {
        leaf1_ecx: BASE_ECX | XSAVE,
        leaf1_edx: BASE_EDX | FPU | FXSR,
        ..baseline_bits()
    };
    assert_eq!(
        GuestCapabilities::from_accepted(
            no_sse,
            Some(ExtendedStatePolicy {
                supported: 1,
                enabled: 1
            })
        ),
        Err(CapabilityError::InconsistentFeature)
    );
}
