// SPDX-License-Identifier: GPL-3.0-or-later

//! Guest feature discovery for Xenora's synthetic x86-64 processor.
//!
//! Bit and state definitions follow Intel SDM Vol. 2 (CPUID, XGETBV) and
//! Vol. 1 (Managing State Using the XSAVE Feature Set). Processor feature
//! numbers follow Microsoft Learn's IsProcessorFeaturePresent documentation.
//! Admission dependencies deliberately model a conservative guest profile.
//! Intel XSAVE support includes x87 and SSE state. This guest chooses a
//! contiguous standard-format YMM high component at offset 576 and does not
//! advertise optional XSAVE instructions or XGETBV index 1.

use super::{
    CPUID_BMI1 as BMI1, CPUID_BMI2 as BMI2, CPUID_CMOV as CMOV, CPUID_CMPXCHG16B as CMPXCHG16B,
    CPUID_CX8 as CX8, CPUID_LAHF_SAHF as LAHF_SAHF, CPUID_LONG_MODE as LONG_MODE,
    CPUID_LZCNT as LZCNT, CPUID_MOVBE as MOVBE, CPUID_POPCNT as POPCNT, CPUID_RDTSCP as RDTSCP,
    CPUID_TSC as TSC,
};

const X87: u32 = 1;
const MMX: u32 = 1 << 23;
const FXSR: u32 = 1 << 24;
const SSE: u32 = 1 << 25;
const SSE2: u32 = 1 << 26;
const SSE3: u32 = 1;
const SSSE3: u32 = 1 << 9;
const SSE41: u32 = 1 << 19;
const SSE42: u32 = 1 << 20;
const XSAVE: u32 = 1 << 26;
const OSXSAVE: u32 = 1 << 27;
const AVX: u32 = 1 << 28;
const FMA: u32 = 1 << 12;
const F16C: u32 = 1 << 29;
const AVX2: u32 = 1 << 5;

const XSTATE_X87: u64 = 1;
const XSTATE_SSE: u64 = 1 << 1;
const XSTATE_AVX: u64 = 1 << 2;
const XSTATE_ALLOWED: u64 = XSTATE_X87 | XSTATE_SSE | XSTATE_AVX;

const BASELINE: CapabilityBits = CapabilityBits {
    leaf1_ecx: CMPXCHG16B | MOVBE | POPCNT,
    leaf1_edx: TSC | CX8 | CMOV,
    leaf7_ebx: BMI1 | BMI2,
    ext1_ecx: LAHF_SAHF | LZCNT,
    ext1_edx: RDTSCP | LONG_MODE,
};

/// Explicitly accepted CPUID features, grouped by their architectural register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapabilityBits {
    pub leaf1_ecx: u32,
    pub leaf1_edx: u32,
    pub leaf7_ebx: u32,
    pub ext1_ecx: u32,
    pub ext1_edx: u32,
}

/// Supported XCR0 components and the fixed guest's enabled components.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtendedStatePolicy {
    pub supported: u64,
    pub enabled: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityError {
    UnsupportedBits,
    InconsistentFeature,
    InvalidXcr0,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XgetbvError {
    Unavailable,
    InvalidIndex,
}

/// Immutable feature-discovery contract. Construction does not consult the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestCapabilities {
    bits: CapabilityBits,
    xstate: Option<ExtendedStatePolicy>,
}

impl Default for GuestCapabilities {
    fn default() -> Self {
        Self::baseline()
    }
}

impl GuestCapabilities {
    /// Existing production policy, independent of optional accepted profiles.
    pub const fn baseline() -> Self {
        Self {
            bits: BASELINE,
            xstate: None,
        }
    }

    /// Construct an explicitly accepted profile after validating the modeled
    /// feature combinations and standard-format extended-state contract.
    pub fn from_accepted(
        bits: CapabilityBits,
        xstate: Option<ExtendedStatePolicy>,
    ) -> Result<Self, CapabilityError> {
        let allowed_ecx =
            BASELINE.leaf1_ecx | SSE3 | SSSE3 | SSE41 | SSE42 | XSAVE | OSXSAVE | AVX | FMA | F16C;
        let allowed_edx = BASELINE.leaf1_edx | X87 | MMX | FXSR | SSE | SSE2;
        if bits.leaf1_ecx & !allowed_ecx != 0
            || bits.leaf1_edx & !allowed_edx != 0
            || bits.leaf7_ebx & !(BASELINE.leaf7_ebx | AVX2) != 0
            || bits.ext1_ecx & !BASELINE.ext1_ecx != 0
            || bits.ext1_edx & !BASELINE.ext1_edx != 0
        {
            return Err(CapabilityError::UnsupportedBits);
        }

        let ecx = |mask| bits.leaf1_ecx & mask == mask;
        let edx = |mask| bits.leaf1_edx & mask == mask;
        if (edx(MMX) && !edx(X87))
            || (edx(FXSR) && !edx(X87))
            || (edx(SSE) && !edx(FXSR | X87))
            || (edx(SSE2) && !edx(SSE))
            || (ecx(SSE3) && !edx(SSE2))
            || (ecx(SSSE3) && (!ecx(SSE3) || !edx(MMX)))
            || (ecx(SSE41) && !ecx(SSSE3))
            || (ecx(SSE42) && !ecx(SSE41))
            || (ecx(XSAVE) && !edx(X87 | FXSR | SSE))
            || (ecx(OSXSAVE) && !ecx(XSAVE))
            || (ecx(AVX) && (!ecx(XSAVE | SSE42) || !edx(SSE | SSE2)))
            || (ecx(FMA) && !ecx(AVX))
            || (ecx(F16C) && !ecx(AVX))
            || (bits.leaf7_ebx & AVX2 != 0 && !ecx(AVX))
            || (ecx(XSAVE) != xstate.is_some())
        {
            return Err(CapabilityError::InconsistentFeature);
        }

        if let Some(state) = xstate {
            let valid_mask = |mask| {
                mask & !XSTATE_ALLOWED == 0
                    && mask & XSTATE_X87 != 0
                    && (mask & XSTATE_AVX == 0 || mask & XSTATE_SSE != 0)
            };
            if !valid_mask(state.supported)
                || state.supported & (XSTATE_X87 | XSTATE_SSE) != XSTATE_X87 | XSTATE_SSE
                || !valid_mask(state.enabled)
                || state.enabled & !state.supported != 0
            {
                return Err(CapabilityError::InvalidXcr0);
            }
            if (state.supported & XSTATE_SSE != 0) != edx(SSE)
                || (state.supported & XSTATE_AVX != 0) != ecx(AVX)
            {
                return Err(CapabilityError::InconsistentFeature);
            }
        }
        Ok(Self { bits, xstate })
    }

    /// Return CPUID in register order EAX, EBX, ECX, EDX.
    pub fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        let word = |text: &[u8; 4]| u32::from_le_bytes(*text);
        match leaf {
            0 => [
                if self.xstate.is_some() { 0x0d } else { 7 },
                word(b"Xeno"),
                word(b"uest"),
                word(b"ra g"),
            ],
            // EBX bits 23:16 report the logical-processor count of the
            // default guest profile (see `host_default_processors`).
            1 => [
                0,
                host_default_processors() << 16,
                self.bits.leaf1_ecx,
                self.bits.leaf1_edx,
            ],
            7 if subleaf == 0 => [0, self.bits.leaf7_ebx, 0, 0],
            0x0d => match (self.xstate, subleaf) {
                (Some(state), 0) => [
                    state.supported as u32,
                    standard_area_size(state.enabled),
                    standard_area_size(state.supported),
                    0,
                ],
                (Some(state), 2) if state.supported & XSTATE_AVX != 0 => [256, 576, 0, 0],
                _ => [0; 4],
            },
            0x8000_0000 => [0x8000_0001, 0, 0, 0],
            0x8000_0001 => [0, 0, self.bits.ext1_ecx, self.bits.ext1_edx],
            _ => [0; 4],
        }
    }

    /// Report fixed XCR0. If OSXSAVE is clear, XGETBV is unavailable (#UD)
    /// even with a bad index. This model implements no other register (#GP).
    pub fn xgetbv(&self, index: u32) -> Result<u64, XgetbvError> {
        if self.bits.leaf1_ecx & OSXSAVE == 0 {
            return Err(XgetbvError::Unavailable);
        }
        if index != 0 {
            return Err(XgetbvError::InvalidIndex);
        }
        self.xstate
            .map(|state| state.enabled)
            .ok_or(XgetbvError::Unavailable)
    }

    /// Model the Win32 processor-feature identifiers backed by this chosen
    /// CPUID/state contract. Other identifiers are outside the policy.
    /// ID 60 (BMI2) follows the current public Microsoft feature table.
    pub fn processor_feature_present(&self, feature: u32) -> bool {
        let ecx = |mask| self.bits.leaf1_ecx & mask == mask;
        let edx = |mask| self.bits.leaf1_edx & mask == mask;
        match feature {
            2 => edx(CX8),
            3 => edx(MMX),
            6 => edx(SSE),
            8 => edx(TSC),
            10 => edx(SSE2),
            13 => ecx(SSE3),
            14 => ecx(CMPXCHG16B),
            // Microsoft documents XSAVE/XRSTOR implementation; the guest
            // additionally requires OSXSAVE so the instructions are usable.
            17 => ecx(XSAVE | OSXSAVE),
            36 => ecx(SSSE3),
            37 => ecx(SSE41),
            38 => ecx(SSE42),
            39 => self.avx_available(),
            40 => self.avx_available() && self.bits.leaf7_ebx & AVX2 != 0,
            60 => self.bits.leaf7_ebx & BMI2 != 0,
            _ => false,
        }
    }

    fn avx_available(&self) -> bool {
        let mask = XSTATE_SSE | XSTATE_AVX;
        self.bits.leaf1_ecx & (AVX | OSXSAVE) == AVX | OSXSAVE
            && self.xgetbv(0).is_ok_and(|enabled| enabled & mask == mask)
    }
}

const fn standard_area_size(mask: u64) -> u32 {
    if mask & XSTATE_AVX != 0 { 832 } else { 576 }
}

/// Logical-processor count for CPUID leaf 1 EBX bits 23:16. This mirrors
/// the `GuestSystemProfile` default in `services::sysinfo` (host
/// parallelism capped at eight) because the CPU engine receives no
/// `ServicesState` profile; on the title path both derive the same count
/// from the same host query.
fn host_default_processors() -> u32 {
    std::thread::available_parallelism().map_or(1u32, |count| count.get().min(8) as u32)
}
