// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded D3D12 root signature model and RTS0 payload encoder/decoder.
//! References: Microsoft DirectX-Specs ResourceBinding, LLVM DXContainer RTS0.
//! This is an original payload codec, not a signed DXBC container or an Xbox ABI.

use crate::memory::GuestMemory;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootError {
    Version,
    Bounds,
    Unsupported,
    Invalid,
    Cost,
    Memory,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub kind: u32,
    pub count: u32,
    pub register: u32,
    pub space: u32,
    pub flags: u32,
    pub offset: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    Table(Vec<Range>),
    Constants {
        register: u32,
        space: u32,
        count: u32,
    },
    Descriptor {
        kind: u32,
        register: u32,
        space: u32,
        flags: u32,
    },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    pub visibility: u32,
    pub binding: Binding,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSignature {
    pub version: u32,
    pub flags: u32,
    pub parameters: Vec<Parameter>,
    // PHOENIX_GRAPHICS_BATCH_V7: preserve every public v1.0/v1.1 sampler word.
    pub static_samplers: Vec<[u32; 13]>,
}
// PHOENIX_NATIVE_BATCH_V9: observed 197/261-range tables are valid
// metadata shapes. Keep the separate 64 KiB payload and root-cost checks.
const MAX_RANGES: usize = 512;
// PHOENIX_NATIVE_BATCH_V10: share codec limit with the COM consumer.
pub(crate) const MAX_PAYLOAD: usize = 64 * 1024;
const APPEND: u32 = u32::MAX;
fn at(base: u64, offset: u64) -> Result<u64, RootError> {
    base.checked_add(offset).ok_or(RootError::Bounds)
}
fn u32g(m: &GuestMemory, a: u64, o: u64) -> Result<u32, RootError> {
    m.read_u32(at(a, o)?).map_err(|_| RootError::Memory)
}
fn u64g(m: &GuestMemory, a: u64, o: u64) -> Result<u64, RootError> {
    m.read_u64(at(a, o)?).map_err(|_| RootError::Memory)
}
fn word(b: &[u8], offset: usize) -> Result<u32, RootError> {
    let end = offset.checked_add(4).ok_or(RootError::Bounds)?;
    let bytes = b.get(offset..end).ok_or(RootError::Bounds)?;
    Ok(u32::from_le_bytes(
        bytes.try_into().map_err(|_| RootError::Bounds)?,
    ))
}
fn offset(b: &[u8], o: usize, min: usize) -> Result<usize, RootError> {
    let n = word(b, o)? as usize;
    if n < min || !n.is_multiple_of(4) || n > b.len() {
        return Err(RootError::Bounds);
    }
    Ok(n)
}
fn words(b: &mut Vec<u8>, values: &[u32]) {
    for n in values {
        b.extend_from_slice(&n.to_le_bytes());
    }
}
fn set(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_le_bytes());
}
fn header(version: u32, count: usize, samplers: u32) -> Result<(), RootError> {
    if !matches!(version, 1 | 2) {
        return Err(RootError::Version);
    }
    if count > 64 {
        return Err(RootError::Cost);
    }
    if samplers > 64 {
        return Err(RootError::Unsupported);
    }
    Ok(())
}
impl RootSignature {
    /// Structural validation for the supported bounded subset. Not the complete D3D12 validator.
    pub fn validate(&self) -> Result<u32, RootError> {
        header(
            self.version,
            self.parameters.len(),
            u32::try_from(self.static_samplers.len()).map_err(|_| RootError::Bounds)?,
        )?;
        for (i, sampler) in self.static_samplers.iter().enumerate() {
            let filter = sampler[0];
            // D3D12 basic/anisotropic filters and reduction variants.
            let base_filter = filter & 0x7f;
            if filter & !0x1ff != 0
                || !matches!(base_filter, 0 | 1 | 4 | 5 | 16 | 17 | 20 | 21 | 0x55)
                || !sampler[1..4].iter().all(|v| (1..=5).contains(v))
                || !f32::from_bits(sampler[4]).is_finite()
                || !(1..=16).contains(&sampler[5])
                || !(1..=8).contains(&sampler[6])
                || sampler[7] > 2
                || sampler[12] > 7
                || f32::from_bits(sampler[8]).is_nan()
                || f32::from_bits(sampler[9]).is_nan()
                || f32::from_bits(sampler[8]) > f32::from_bits(sampler[9])
            {
                return Err(RootError::Invalid);
            }
            // Same s-register/space may only be reused by disjoint visibility.
            if self.static_samplers[..i].iter().any(|prev| {
                prev[10] == sampler[10]
                    && prev[11] == sampler[11]
                    && (prev[12] == 0 || sampler[12] == 0 || prev[12] == sampler[12])
            }) {
                return Err(RootError::Invalid);
            }
        }
        if self.flags & !0x0fff != 0 {
            return Err(RootError::Unsupported);
        }
        let mut cost = 0u32;
        for p in &self.parameters {
            if p.visibility > 7 {
                return Err(RootError::Invalid);
            }
            let add = match &p.binding {
                Binding::Constants { count, .. } => {
                    if *count == 0 {
                        return Err(RootError::Invalid);
                    }
                    *count
                }
                Binding::Descriptor { kind, flags, .. } => {
                    if !matches!(*kind, 2..=4)
                        || (*flags & !0x0e != 0)
                        || flags.count_ones() > 1
                        || self.version == 1 && *flags != 0
                    {
                        return Err(RootError::Invalid);
                    }
                    2
                }
                Binding::Table(ranges) => {
                    if ranges.is_empty() || ranges.len() > MAX_RANGES {
                        return Err(RootError::Bounds);
                    }
                    let sampler = ranges[0].kind == 3;
                    let mut cursor = 0u32;
                    let mut occupied: Vec<(u32, u32)> = Vec::new();
                    for r in ranges {
                        if r.kind > 3
                            || (r.kind == 3) != sampler
                            || r.count == 0
                            || r.count == u32::MAX
                        {
                            return Err(RootError::Unsupported);
                        }
                        if self.version == 1 && r.flags != 0
                            || r.flags & !0x1000f != 0
                            || (r.flags & 0x0e).count_ones() > 1
                            || sampler && r.flags & !1 != 0
                        {
                            return Err(RootError::Invalid);
                        }
                        r.register
                            .checked_add(r.count - 1)
                            .ok_or(RootError::Bounds)?;
                        let start = if r.offset == APPEND { cursor } else { r.offset };
                        let end = start.checked_add(r.count).ok_or(RootError::Bounds)?;
                        if occupied.iter().any(|&(a, b)| start < b && a < end) {
                            return Err(RootError::Invalid);
                        }
                        occupied.push((start, end));
                        cursor = end;
                    }
                    1
                }
            };
            cost = cost.checked_add(add).ok_or(RootError::Cost)?;
            if cost > 64 {
                return Err(RootError::Cost);
            }
        }
        Ok(cost)
    }
    /// Read the public x64 D3D12_VERSIONED_ROOT_SIGNATURE_DESC layout.
    /// No host pointer dereferences, and no allocation proportional to unchecked counts.
    pub fn from_guest(m: &GuestMemory, desc: u64) -> Result<Self, RootError> {
        if desc == 0 {
            return Err(RootError::Memory);
        }
        let version = u32g(m, desc, 0)?;
        let count = u32g(m, desc, 8)? as usize;
        let samplers = u32g(m, desc, 24)?;
        header(version, count, samplers)?;
        let params = u64g(m, desc, 16)?;
        let flags = u32g(m, desc, 40)?;
        if count > 0 && params == 0 {
            return Err(RootError::Memory);
        }
        let mut parameters = Vec::with_capacity(count);
        for i in 0..count {
            let p = at(params, 32 * i as u64)?;
            let kind = u32g(m, p, 0)?;
            let visibility = u32g(m, p, 24)?;
            let binding = match kind {
                0 => {
                    let n = u32g(m, p, 8)? as usize;
                    if n == 0 || n > MAX_RANGES {
                        return Err(RootError::Bounds);
                    }
                    let ptr = u64g(m, p, 16)?;
                    if ptr == 0 {
                        return Err(RootError::Memory);
                    }
                    let mut ranges = Vec::with_capacity(n);
                    for j in 0..n {
                        let r = at(ptr, j as u64 * if version == 1 { 20 } else { 24 })?;
                        ranges.push(Range {
                            kind: u32g(m, r, 0)?,
                            count: u32g(m, r, 4)?,
                            register: u32g(m, r, 8)?,
                            space: u32g(m, r, 12)?,
                            flags: if version == 1 { 0 } else { u32g(m, r, 16)? },
                            offset: u32g(m, r, if version == 1 { 16 } else { 20 })?,
                        });
                    }
                    Binding::Table(ranges)
                }
                1 => Binding::Constants {
                    register: u32g(m, p, 8)?,
                    space: u32g(m, p, 12)?,
                    count: u32g(m, p, 16)?,
                },
                2..=4 => Binding::Descriptor {
                    kind,
                    register: u32g(m, p, 8)?,
                    space: u32g(m, p, 12)?,
                    flags: if version == 1 { 0 } else { u32g(m, p, 16)? },
                },
                _ => return Err(RootError::Unsupported),
            };
            parameters.push(Parameter {
                visibility,
                binding,
            });
        }
        let sampler_ptr = u64g(m, desc, 32)?;
        if samplers != 0 && sampler_ptr == 0 {
            return Err(RootError::Memory);
        }
        let mut static_samplers = Vec::with_capacity(samplers as usize);
        for i in 0..u64::from(samplers) {
            let start = at(sampler_ptr, i * 52)?;
            let mut record = [0u32; 13];
            for (j, v) in record.iter_mut().enumerate() {
                *v = u32g(m, start, j as u64 * 4)?;
            }
            static_samplers.push(record);
        }
        let root = Self {
            version,
            flags,
            parameters,
            static_samplers,
        };
        root.validate()?;
        Ok(root)
    }
    /// Encode only RTS0 payload bytes, without claiming DXBC signing or device compatibility.
    pub fn encode_rts0(&self) -> Result<Vec<u8>, RootError> {
        self.validate()?;
        let n = self.parameters.len();
        let mut b = Vec::new();
        words(
            &mut b,
            &[
                self.version,
                n as u32,
                24,
                self.static_samplers.len() as u32,
                0,
                self.flags,
            ],
        );
        b.resize(24 + 12 * n, 0);
        for (i, p) in self.parameters.iter().enumerate() {
            let h = 24 + i * 12;
            let start = b.len() as u32;
            let kind = match &p.binding {
                Binding::Table(_) => 0,
                Binding::Constants { .. } => 1,
                Binding::Descriptor { kind, .. } => *kind,
            };
            set(&mut b, h, kind);
            set(&mut b, h + 4, p.visibility);
            set(&mut b, h + 8, start);
            match &p.binding {
                Binding::Constants {
                    register,
                    space,
                    count,
                } => words(&mut b, &[*register, *space, *count]),
                Binding::Descriptor {
                    register,
                    space,
                    flags,
                    ..
                } => {
                    words(&mut b, &[*register, *space]);
                    if self.version == 2 {
                        words(&mut b, &[*flags]);
                    }
                }
                Binding::Table(ranges) => {
                    words(&mut b, &[ranges.len() as u32, start + 8]);
                    for r in ranges {
                        words(&mut b, &[r.kind, r.count, r.register, r.space]);
                        if self.version == 2 {
                            words(&mut b, &[r.flags]);
                        }
                        words(&mut b, &[r.offset]);
                    }
                }
            }
        }
        let sampler_offset = b.len() as u32;
        for sampler in &self.static_samplers {
            words(&mut b, sampler);
        }
        if b.len() > MAX_PAYLOAD {
            return Err(RootError::Bounds);
        }
        set(&mut b, 16, sampler_offset);
        Ok(b)
    }
    /// Parse a bounded standalone RTS0 payload. Reject overlapping spans and unsupported features.
    pub fn decode_rts0(b: &[u8]) -> Result<Self, RootError> {
        if b.len() < 24 || b.len() > MAX_PAYLOAD {
            return Err(RootError::Bounds);
        }
        let version = word(b, 0)?;
        let n = word(b, 4)? as usize;
        let sampler_count = word(b, 12)?;
        header(version, n, sampler_count)?;
        let first = if n == 0 { 24 } else { offset(b, 8, 24)? };
        let end = first + 12 * n;
        if end > b.len() {
            return Err(RootError::Bounds);
        }
        let mut spans: Vec<(usize, usize)> = vec![(0, 24), (first, end)];
        let mut parameters = Vec::with_capacity(n);
        for i in 0..n {
            let h = first + i * 12;
            let kind = word(b, h)?;
            let visibility = word(b, h + 4)?;
            let p = offset(b, h + 8, 24)?;
            let binding = match kind {
                0 => {
                    claim(&mut spans, b, p, 8)?;
                    let n = word(b, p)? as usize;
                    if n == 0 || n > MAX_RANGES {
                        return Err(RootError::Bounds);
                    }
                    let r = offset(b, p + 4, 24)?;
                    let stride = if version == 1 { 20 } else { 24 };
                    claim(&mut spans, b, r, n * stride)?;
                    let mut ranges = Vec::with_capacity(n);
                    for i in 0..n {
                        let q = r + i * stride;
                        ranges.push(Range {
                            kind: word(b, q)?,
                            count: word(b, q + 4)?,
                            register: word(b, q + 8)?,
                            space: word(b, q + 12)?,
                            flags: if version == 1 { 0 } else { word(b, q + 16)? },
                            offset: word(b, q + stride - 4)?,
                        });
                    }
                    Binding::Table(ranges)
                }
                1 => {
                    claim(&mut spans, b, p, 12)?;
                    Binding::Constants {
                        register: word(b, p)?,
                        space: word(b, p + 4)?,
                        count: word(b, p + 8)?,
                    }
                }
                2..=4 => {
                    claim(&mut spans, b, p, if version == 1 { 8 } else { 12 })?;
                    Binding::Descriptor {
                        kind,
                        register: word(b, p)?,
                        space: word(b, p + 4)?,
                        flags: if version == 1 { 0 } else { word(b, p + 8)? },
                    }
                }
                _ => return Err(RootError::Unsupported),
            };
            parameters.push(Parameter {
                visibility,
                binding,
            });
        }
        let mut static_samplers = Vec::with_capacity(sampler_count as usize);
        if sampler_count > 0 {
            let start = offset(b, 16, 24)?;
            claim(&mut spans, b, start, sampler_count as usize * 52)?;
            for i in 0..sampler_count as usize {
                let mut record = [0u32; 13];
                for (j, v) in record.iter_mut().enumerate() {
                    *v = word(b, start + i * 52 + j * 4)?;
                }
                static_samplers.push(record);
            }
        }
        spans.sort_unstable();
        let mut cursor = 0usize;
        for (start, end) in spans {
            if start != cursor {
                return Err(RootError::Bounds);
            }
            cursor = end;
        }
        if cursor != b.len() {
            return Err(RootError::Bounds);
        }
        let root = Self {
            version,
            flags: word(b, 20)?,
            parameters,
            static_samplers,
        };
        root.validate()?;
        Ok(root)
    }
}
fn claim(
    spans: &mut Vec<(usize, usize)>,
    b: &[u8],
    start: usize,
    len: usize,
) -> Result<(), RootError> {
    let end = start.checked_add(len).ok_or(RootError::Bounds)?;
    if end > b.len() || spans.iter().any(|&(a, z)| start < z && a < end) {
        return Err(RootError::Bounds);
    }
    spans.push((start, end));
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn example(version: u32) -> RootSignature {
        RootSignature {
            static_samplers: vec![],
            version,
            flags: 1,
            parameters: vec![
                Parameter {
                    visibility: 0,
                    binding: Binding::Constants {
                        register: 0,
                        space: 0,
                        count: 4,
                    },
                },
                Parameter {
                    visibility: 5,
                    binding: Binding::Table(vec![
                        Range {
                            kind: 0,
                            count: 2,
                            register: 0,
                            space: 0,
                            flags: if version == 2 { 4 } else { 0 },
                            offset: APPEND,
                        },
                        Range {
                            kind: 0,
                            count: 1,
                            register: 2,
                            space: 0,
                            flags: 0,
                            offset: APPEND,
                        },
                    ]),
                },
                Parameter {
                    visibility: 1,
                    binding: Binding::Descriptor {
                        kind: 2,
                        register: 1,
                        space: 0,
                        flags: 0,
                    },
                },
            ],
        }
    }
    #[test]
    fn wave18_v1_known_words() {
        let r = RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![Parameter {
                visibility: 5,
                binding: Binding::Constants {
                    register: 2,
                    space: 3,
                    count: 4,
                },
            }],
        };
        let expected: [u32; 12] = [1, 1, 24, 0, 48, 0, 1, 5, 36, 2, 3, 4];
        let bytes: Vec<u8> = expected.into_iter().flat_map(u32::to_le_bytes).collect();
        assert_eq!(r.encode_rts0().unwrap(), bytes);
        assert_eq!(RootSignature::decode_rts0(&bytes), Ok(r));
    }
    #[test]
    fn wave18_both_versions() {
        for v in [1, 2] {
            let r = example(v);
            assert_eq!(r.validate(), Ok(7));
            assert_eq!(RootSignature::decode_rts0(&r.encode_rts0().unwrap()), Ok(r));
        }
    }
    #[test]
    fn wave18_empty() {
        let r = RootSignature {
            static_samplers: vec![],
            version: 1,
            flags: 0,
            parameters: vec![],
        };
        assert_eq!(RootSignature::decode_rts0(&r.encode_rts0().unwrap()), Ok(r));
    }
    #[test]
    fn wave18_cost() {
        let mut r = example(1);
        r.parameters[0].binding = Binding::Constants {
            register: 0,
            space: 0,
            count: 64,
        };
        assert_eq!(r.validate(), Err(RootError::Cost));
    }
    #[test]
    fn wave18_invalid_version() {
        assert_eq!(example(3).validate(), Err(RootError::Version));
    }
    #[test]
    fn wave18_truncations() {
        let b = example(2).encode_rts0().unwrap();
        for n in 0..b.len() {
            assert!(RootSignature::decode_rts0(&b[..n]).is_err(), "length {n}");
        }
    }
    #[test]
    fn wave18_bad_offsets() {
        let mut b = example(1).encode_rts0().unwrap();
        set(&mut b, 32, 24);
        assert_eq!(RootSignature::decode_rts0(&b), Err(RootError::Bounds));
        set(&mut b, 32, u32::MAX);
        assert!(RootSignature::decode_rts0(&b).is_err());
    }
    #[test]
    fn wave18_samplers_truncated() {
        let mut b = example(1).encode_rts0().unwrap();
        set(&mut b, 12, 1);
        assert!(RootSignature::decode_rts0(&b).is_err());
    }
    #[test]
    fn phoenix_v7_static_sampler_roundtrip() {
        for version in [1, 2] {
            let mut r = example(version);
            r.static_samplers = (0..22)
                .map(|reg| [0x15, 1, 3, 3, 0, 1, 1, 0, 0, 12.0f32.to_bits(), reg, 1, 0])
                .collect();
            let b = r.encode_rts0().unwrap();
            assert_eq!(word(&b, 12).unwrap(), 22);
            assert_eq!(RootSignature::decode_rts0(&b), Ok(r.clone()));
            assert!(RootSignature::decode_rts0(&b[..b.len() - 1]).is_err());
            let mut overlapping = b.clone();
            set(&mut overlapping, 16, 24);
            assert!(RootSignature::decode_rts0(&overlapping).is_err());
            r.static_samplers.push(r.static_samplers[0]);
            assert_eq!(r.validate(), Err(RootError::Invalid));
        }
    }
    #[test]
    fn wave18_mixed_ranges() {
        let mut r = example(1);
        if let Binding::Table(ranges) = &mut r.parameters[1].binding {
            ranges[1].kind = 3;
        }
        assert_eq!(r.validate(), Err(RootError::Unsupported));
    }
    #[test]
    fn wave18_overlapping_ranges() {
        let mut r = example(1);
        if let Binding::Table(ranges) = &mut r.parameters[1].binding {
            ranges[1].offset = 1;
        }
        assert_eq!(r.validate(), Err(RootError::Invalid));
    }
    #[test]
    fn wave18_v1_flags() {
        let mut r = example(1);
        if let Binding::Table(ranges) = &mut r.parameters[1].binding {
            ranges[0].flags = 4;
        }
        assert_eq!(r.validate(), Err(RootError::Invalid));
    }
    #[test]
    fn wave18_unbounded_ranges() {
        let mut r = example(2);
        if let Binding::Table(ranges) = &mut r.parameters[1].binding {
            ranges[0].count = u32::MAX;
        }
        assert_eq!(r.validate(), Err(RootError::Unsupported));
    }
}

#[cfg(test)]
#[test]
fn phoenix_v9_large_root_table_roundtrip() {
    let ranges = (0..261u32)
        .map(|i| Range {
            kind: 0,
            count: 1,
            register: i,
            space: 1,
            flags: 0,
            offset: i,
        })
        .collect();
    let model = RootSignature {
        version: 2,
        flags: 0x401,
        parameters: vec![Parameter {
            visibility: 0,
            binding: Binding::Table(ranges),
        }],
        static_samplers: vec![],
    };
    assert_eq!(model.validate(), Ok(1));
    assert_eq!(
        RootSignature::decode_rts0(&model.encode_rts0().unwrap()).unwrap(),
        model
    );
    let mut bad = model.clone();
    if let Binding::Table(ranges) = &mut bad.parameters[0].binding {
        ranges.resize(
            513,
            Range {
                kind: 0,
                count: 1,
                register: 0,
                space: 1,
                flags: 0,
                offset: 0,
            },
        );
    }
    assert!(bad.validate().is_err());
}
