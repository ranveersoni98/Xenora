// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure builder for Metal function constant values and their specialization key.
//!
//! Metal exposes *function constants* as compile-time constants declared in MSL
//! with `constant <type> name [[function_constant(index)]];`. The host supplies
//! their values through `MTLFunctionConstantValues` before creating a function
//! (`newFunctionWithName:constantValues:error:`), or per pipeline through
//! `MTLComputePipelineDescriptor`/`MTLRenderPipelineDescriptor` function
//! descriptors. Apple's reference:
//!
//! * <https://developer.apple.com/documentation/metal/mtlfunctionconstantvalues>
//! * <https://developer.apple.com/documentation/metal/mtlfunctionconstant>
//! * <https://developer.apple.com/documentation/metal/mtldatatype>
//!
//! This module deliberately does not touch the Objective-C runtime: the Metal
//! crate's `objc2-metal` feature set does not enable `MTLFunctionConstantValues`
//! and `Cargo.toml` is outside this change's scope. Instead it provides the
//! pure, testable half that the rest of a future integration needs:
//!
//! * [`ConstantValue`] / [`ConstantType`]: a typed value (bool, 8/16/32/64-bit
//!   signed and unsigned integers, binary32 and binary16) that knows the byte
//!   width and `MTLDataType` case name it maps to.
//! * [`FunctionConstantValues`]: an indexed, last-write-wins builder mirroring
//!   `setConstantValue:type:atIndex:` semantics, iterated in ascending index
//!   order.
//! * [`FunctionConstantValues::encoded`]: a canonical, versioned byte encoding
//!   suitable for feeding both a hasher and a raw `setConstantValue:type:atIndex:`
//!   pointer.
//! * [`FunctionConstantValues::specialization_key`]: a stable 128-bit digest of
//!   that encoding for pipeline/metallib cache reuse.
//!
//! Applying a value to Metal is a thin, unsafe layer on top of this module:
//! allocate `MTLFunctionConstantValues`, then for each entry call
//! `setConstantValue(&bytes as *const _ as *const c_void, metal_data_type,
//! index as NSUInteger)`, where `metal_data_type` is the `MTLDataType` constant
//! named by [`ConstantType::metal_type_name`]. Integers are little-endian,
//! matching Apple Silicon's native byte order.
//!
//! # Evaluation: is specializing Xenora's generated MSL worth it?
//!
//! Evidence base: `crates/shader/src/lib_parts/compile.rs` (the per-program MSL
//! emitter), `crates/shader/src/native_wave64.rs` and
//! `crates/metal/src/archive.rs` (source-keyed library cache).
//!
//! What Xenora already does. The emitter is *already* specialized at source
//! generation time: helper blocks and parameters are included only when the
//! lifted program needs them (`flags.dots`, `flags.packed_f16`, `flags.samples`,
//! `flags.image_loads`, ... in `compile.rs` around lines 604-680), threadgroup
//! limits are emitted statically (`[[max_total_threads_per_threadgroup(512)]]`,
//! line 684), and texture access qualifiers are chosen per program
//! (`texture2d<float, access::sample>` vs `access::read`/`access::read_write`,
//! lines 593-601). Libraries are then content-addressed by SHA-256 over the
//! exact MSL plus compile options (`archive.rs`, `library_cache_id` around line
//! 1079), so two variants never share a metallib today.
//!
//! Candidates for actual function constants:
//!
//! * **Wave width / threadgroup width.** Xenora's Wave64 MSL checks the runtime
//!   threadgroup width (`if(width != 64u) return;`,
//!   `phoenix_v34_divergent.rs:280`, `native_v15.rs:449`,
//!   `native_wave64.rs:596`). A function constant cannot express Metal's SIMD
//!   width: SIMD width is a GPU property, not a compile-time constant, and the
//!   width check is already a cheap uniform branch. Expected benefit: none.
//! * **Feature flags.** Whether a program uses LDS, atomics, sampling or f16
//!   helpers is known in Rust before emission. Moving those decisions into
//!   `[[function_constant]]` declarations would let one library serve several
//!   programs, but Xenora compiles once per program on the actual device, so
//!   the saved compiles are only realized if variants are batched ahead of
//!   time. Expected benefit: small, cache-dependent.
//! * **Texture format.** Format is a property of the bound `MTLTexture`, not of
//!   the function; MSL only sees a texture type and access qualifier. A
//!   constant can select an access path, but Xenora already selects it in the
//!   source. Expected benefit: none.
//! * **Debug/validation toggles.** Counters, fault reporting or validation-only
//!   code paths are a natural fit: one source, two pipelines. Expected benefit:
//!   small but real for developer builds.
//!
//! Conclusion: specializing the current MSL is not worth adopting broadly. The
//! source is already specialized, the cache is keyed by source, and the most
//! obvious "variants" (wave width, texture format) are not function-constant
//! material. Keep this builder for the narrow cases where one source genuinely
//! serves several pipelines (debug toggles, batched feature variants), and make
//! any adoption measurement-driven: compare pipeline compile time and binary
//! archive size with and without constants, and include
//! [`FunctionConstantValues::specialization_key`] in the pipeline cache key so
//! two constant sets can never collide.

use std::collections::BTreeMap;

/// Domain separator for the canonical encoding, bumped if the layout changes.
const ENCODING_DOMAIN: &[u8] = b"xenora-function-constants-v1\0";

/// FNV-1a 128-bit offset basis.
const FNV128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;

/// FNV-1a 128-bit prime.
const FNV128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// The Metal data type of one function constant.
///
/// Each variant maps to one scalar `MTLDataType` case accepted by
/// `setConstantValue:type:atIndex:`; see
/// <https://developer.apple.com/documentation/metal/mtldatatype>.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConstantType {
    /// `bool`, one byte (`MTLDataTypeBool`).
    Bool,
    /// `int8_t`, one byte (`MTLDataTypeChar`).
    I8,
    /// `uint8_t`, one byte (`MTLDataTypeUChar`).
    U8,
    /// `int16_t`, two bytes (`MTLDataTypeShort`).
    I16,
    /// `uint16_t`, two bytes (`MTLDataTypeUShort`).
    U16,
    /// `int32_t`, four bytes (`MTLDataTypeInt`).
    I32,
    /// `uint32_t`, four bytes (`MTLDataTypeUInt`).
    U32,
    /// `int64_t`, eight bytes (`MTLDataTypeLong`).
    I64,
    /// `uint64_t`, eight bytes (`MTLDataTypeULong`).
    U64,
    /// IEEE-754 binary32, four bytes (`MTLDataTypeFloat`).
    F32,
    /// IEEE-754 binary16, two bytes (`MTLDataTypeHalf`).
    Half,
}

impl ConstantType {
    /// Byte width of one value as passed to Metal.
    pub const fn size(self) -> usize {
        match self {
            Self::Bool | Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 | Self::Half => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::I64 | Self::U64 => 8,
        }
    }

    /// The `MTLDataType` case name this type maps to.
    pub const fn metal_type_name(self) -> &'static str {
        match self {
            Self::Bool => "MTLDataTypeBool",
            Self::I8 => "MTLDataTypeChar",
            Self::U8 => "MTLDataTypeUChar",
            Self::I16 => "MTLDataTypeShort",
            Self::U16 => "MTLDataTypeUShort",
            Self::I32 => "MTLDataTypeInt",
            Self::U32 => "MTLDataTypeUInt",
            Self::I64 => "MTLDataTypeLong",
            Self::U64 => "MTLDataTypeULong",
            Self::F32 => "MTLDataTypeFloat",
            Self::Half => "MTLDataTypeHalf",
        }
    }

    /// Stable one-byte tag used by the canonical encoding.
    const fn tag(self) -> u8 {
        match self {
            Self::Bool => 1,
            Self::I8 => 2,
            Self::U8 => 3,
            Self::I16 => 4,
            Self::U16 => 5,
            Self::I32 => 6,
            Self::U32 => 7,
            Self::I64 => 8,
            Self::U64 => 9,
            Self::F32 => 10,
            Self::Half => 11,
        }
    }
}

/// One typed function constant value.
///
/// `F32` and `Half` store IEEE bit patterns (`u32`/`u16`) rather than float
/// types, so the enum is `Eq`, `Hash` and byte-exact (NaN payloads included).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConstantValue {
    Bool(bool),
    I8(i8),
    U8(u8),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    /// IEEE-754 binary32 bits; build with [`ConstantValue::f32`].
    F32(u32),
    /// IEEE-754 binary16 bits; build with [`ConstantValue::half`] or
    /// [`ConstantValue::half_from_f32`].
    Half(u16),
}

impl ConstantValue {
    /// A binary32 value from a Rust float.
    pub fn f32(value: f32) -> Self {
        Self::F32(value.to_bits())
    }

    /// A binary16 value from its IEEE bit pattern.
    pub const fn half(bits: u16) -> Self {
        Self::Half(bits)
    }

    /// A binary16 value rounded from binary32 (round-to-nearest, ties-to-even).
    pub fn half_from_f32(value: f32) -> Self {
        Self::Half(half_bits_from_f32(value))
    }

    /// The type of this value.
    pub const fn constant_type(self) -> ConstantType {
        match self {
            Self::Bool(_) => ConstantType::Bool,
            Self::I8(_) => ConstantType::I8,
            Self::U8(_) => ConstantType::U8,
            Self::I16(_) => ConstantType::I16,
            Self::U16(_) => ConstantType::U16,
            Self::I32(_) => ConstantType::I32,
            Self::U32(_) => ConstantType::U32,
            Self::I64(_) => ConstantType::I64,
            Self::U64(_) => ConstantType::U64,
            Self::F32(_) => ConstantType::F32,
            Self::Half(_) => ConstantType::Half,
        }
    }

    /// The binary32 value of an `F32` constant.
    pub fn as_f32(self) -> Option<f32> {
        match self {
            Self::F32(bits) => Some(f32::from_bits(bits)),
            _ => None,
        }
    }

    /// Appends this value's little-endian bytes to `out`.
    pub fn encode_into(self, out: &mut Vec<u8>) {
        match self {
            Self::Bool(value) => out.push(u8::from(value)),
            Self::I8(value) => out.push(value as u8),
            Self::U8(value) => out.push(value),
            Self::I16(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::U16(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::I32(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::U32(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::I64(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::U64(value) => out.extend_from_slice(&value.to_le_bytes()),
            Self::F32(bits) => out.extend_from_slice(&bits.to_le_bytes()),
            Self::Half(bits) => out.extend_from_slice(&bits.to_le_bytes()),
        }
    }
}

/// Indexed collection of function constant values.
///
/// Mirrors `MTLFunctionConstantValues`: setting an index twice keeps the last
/// value, and entries are independent of insertion order. Indices are
/// `NSUInteger` on the Metal side, so they are `usize` here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionConstantValues {
    entries: BTreeMap<usize, ConstantValue>,
}

impl FunctionConstantValues {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets `index` to `value`, replacing any previous value, and returns the
    /// previous value.
    pub fn set(&mut self, index: usize, value: ConstantValue) -> Option<ConstantValue> {
        self.entries.insert(index, value)
    }

    /// Builder form of [`set`](Self::set).
    pub fn with(mut self, index: usize, value: ConstantValue) -> Self {
        self.entries.insert(index, value);
        self
    }

    /// The value at `index`, if set.
    pub fn get(&self, index: usize) -> Option<ConstantValue> {
        self.entries.get(&index).copied()
    }

    /// Removes `index`, returning its value.
    pub fn remove(&mut self, index: usize) -> Option<ConstantValue> {
        self.entries.remove(&index)
    }

    /// Number of distinct indices.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no index is set.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drops every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Entries in ascending index order.
    pub fn iter(&self) -> impl Iterator<Item = (usize, ConstantValue)> + '_ {
        self.entries.iter().map(|(index, value)| (*index, *value))
    }

    /// Canonical encoding:
    ///
    /// ```text
    /// "xenora-function-constants-v1\0"
    /// u64 LE entry count
    /// per entry, ascending index:
    ///   u64 LE index
    ///   u8 type tag (ConstantType::tag)
    ///   value bytes (ConstantType::size, little-endian)
    /// ```
    ///
    /// The type tag keeps values with equal bytes but different types (for
    /// example `U32(0)` and `F32(0.0)`) distinct.
    pub fn encoded(&self) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(ENCODING_DOMAIN.len() + 8 + self.entries.len() * (8 + 1 + 8));
        out.extend_from_slice(ENCODING_DOMAIN);
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for (index, value) in &self.entries {
            out.extend_from_slice(&(*index as u64).to_le_bytes());
            out.push(value.constant_type().tag());
            value.encode_into(&mut out);
        }
        out
    }

    /// Stable 128-bit key over [`encoded`](Self::encoded) for cache reuse.
    ///
    /// FNV-1a is used instead of `DefaultHasher` because the key must be stable
    /// across processes and Rust releases (a persisted pipeline/archive cache
    /// outlives one binary), and instead of SHA-256 to avoid depending on the
    /// archive module's private hasher. It is a cache key, not a security
    /// boundary: an attacker-controlled constant set could be made to collide,
    /// which at worst reuses a pipeline built from the same MSL with different
    /// constant values. Callers that treat the archive as adversarial should
    /// hash [`encoded`](Self::encoded) with a cryptographic digest instead.
    pub fn specialization_key(&self) -> SpecializationKey {
        SpecializationKey(fnv1a_128(&self.encoded()))
    }
}

/// Stable digest of a [`FunctionConstantValues`] set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpecializationKey(u128);

impl SpecializationKey {
    /// The raw 128-bit digest.
    pub const fn bits(self) -> u128 {
        self.0
    }

    /// Lowercase zero-padded hexadecimal form, suitable for file names.
    pub fn hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// FNV-1a over `bytes`.
fn fnv1a_128(bytes: &[u8]) -> u128 {
    let mut hash = FNV128_OFFSET;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(FNV128_PRIME);
    }
    hash
}

/// Rounds binary32 to binary16 (round-to-nearest, ties-to-even), returning the
/// IEEE-754 binary16 bit pattern.
///
/// Works on the integer significand, so each value is rounded exactly once:
/// a binary32 normal is `significand * 2^(exponent - 150)` with a 24-bit
/// `significand`. In the half subnormal range the target ULP is 2^-24, in the
/// normal range it has 11 significant bits (24 - 13), and above exponent 142
/// the value is past the largest finite half.
pub fn half_bits_from_f32(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let magnitude = bits & 0x7fff_ffff;
    let exponent = (magnitude >> 23) as i32;
    let mantissa = magnitude & 0x007f_ffff;
    if exponent == 0xff {
        // Infinity keeps its quiet form; any NaN becomes the canonical quiet
        // NaN so a payload never masquerades as a different value.
        return sign | 0x7c00 | (u16::from(mantissa != 0) * 0x0200);
    }
    if exponent == 0 {
        // A binary32 subnormal is below 2^-126, far under the smallest half
        // subnormal (2^-24), so it rounds to signed zero.
        return sign;
    }
    let significand = mantissa | 0x0080_0000;
    if exponent > 142 {
        // >= 2^16, above the largest finite half (65504).
        return sign | 0x7c00;
    }
    if exponent <= 112 {
        // Half subnormal: ULP 2^-24, so shift = 126 - exponent (14..=).
        let shift = (126 - exponent) as u32;
        if shift > 24 {
            // significand < 2^24 <= 2^(shift-1): below half an ULP.
            return sign;
        }
        // 1024 is the smallest normal encoding (0x0400), so no special case.
        return sign | round_to_even(significand, shift) as u16;
    }
    // Normal half: exponent 1..=30, 11-bit significand (24 - 13).
    let half_exponent = (exponent - 112) as u16;
    let rounded = round_to_even(significand, 13) as u16; // 1024..=2048
    if rounded == 2048 {
        // Rounding carried out of the mantissa: next exponent, zero mantissa.
        let next = half_exponent + 1;
        return sign | if next >= 0x1f { 0x7c00 } else { next << 10 };
    }
    sign | (half_exponent << 10) | (rounded & 0x03ff)
}

/// Rounds `value / 2^shift` to nearest, ties to even. `shift` must be 1..=24.
fn round_to_even(value: u32, shift: u32) -> u32 {
    debug_assert!((1..=24).contains(&shift));
    let truncated = value >> shift;
    let remainder = value & ((1u32 << shift) - 1);
    let halfway = 1u32 << (shift - 1);
    if remainder > halfway || (remainder == halfway && truncated & 1 == 1) {
        truncated + 1
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> FunctionConstantValues {
        FunctionConstantValues::new()
            .with(0, ConstantValue::U32(0x0102_0304))
            .with(2, ConstantValue::Bool(true))
            .with(1, ConstantValue::f32(-1.5))
    }

    #[test]
    fn builder_is_indexed_and_last_write_wins() {
        let mut values = FunctionConstantValues::new();
        assert!(values.is_empty());
        assert_eq!(values.set(3, ConstantValue::U8(7)), None);
        assert_eq!(values.set(1, ConstantValue::I64(-2)), None);
        assert_eq!(
            values.set(3, ConstantValue::U8(9)),
            Some(ConstantValue::U8(7))
        );
        assert_eq!(values.len(), 2);
        assert_eq!(values.get(3), Some(ConstantValue::U8(9)));
        assert_eq!(values.get(0), None);
        assert_eq!(
            values.iter().collect::<Vec<_>>(),
            vec![(1, ConstantValue::I64(-2)), (3, ConstantValue::U8(9))]
        );
        assert_eq!(values.remove(1), Some(ConstantValue::I64(-2)));
        assert_eq!(values.len(), 1);
        values.clear();
        assert!(values.is_empty());
    }

    #[test]
    fn encoded_layout_is_canonical_and_type_tagged() {
        let values = FunctionConstantValues::new()
            .with(0, ConstantValue::U32(0x0102_0304))
            .with(2, ConstantValue::Bool(true));
        let mut expected = Vec::new();
        expected.extend_from_slice(b"xenora-function-constants-v1\0");
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.extend_from_slice(&0u64.to_le_bytes());
        expected.push(ConstantType::U32.tag());
        expected.extend_from_slice(&0x0102_0304u32.to_le_bytes());
        expected.extend_from_slice(&2u64.to_le_bytes());
        expected.push(ConstantType::Bool.tag());
        expected.push(1);
        assert_eq!(values.encoded(), expected);
    }

    #[test]
    fn insertion_order_does_not_change_the_key() {
        let ascending = FunctionConstantValues::new()
            .with(0, ConstantValue::I32(-7))
            .with(1, ConstantValue::Half(0x3c00));
        let descending = FunctionConstantValues::new()
            .with(1, ConstantValue::Half(0x3c00))
            .with(0, ConstantValue::I32(-7));
        assert_eq!(ascending.encoded(), descending.encoded());
        assert_eq!(
            ascending.specialization_key(),
            descending.specialization_key()
        );
    }

    #[test]
    fn key_distinguishes_type_index_and_value() {
        let base = FunctionConstantValues::new().with(0, ConstantValue::U32(0));
        let other_type = FunctionConstantValues::new().with(0, ConstantValue::F32(0));
        let other_index = FunctionConstantValues::new().with(1, ConstantValue::U32(0));
        let other_value = FunctionConstantValues::new().with(0, ConstantValue::U32(1));
        let mut keys = vec![
            base.specialization_key(),
            other_type.specialization_key(),
            other_index.specialization_key(),
            other_value.specialization_key(),
        ];
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn key_is_pinned_to_independent_fnv_values() {
        // The expected digests were derived by evaluating FNV-1a 128 over the
        // documented encoding with an independent script, not by this code.
        assert_eq!(
            FunctionConstantValues::new().specialization_key().hex(),
            "8b2fb92facf8d150c0867e5567d3e405"
        );
        assert_eq!(
            sample().specialization_key().hex(),
            "78a7d593b1479d505e663d65c9066a21"
        );
    }

    #[test]
    fn type_sizes_match_encoded_widths() {
        let values = vec![
            ConstantValue::Bool(false),
            ConstantValue::I8(-1),
            ConstantValue::U8(1),
            ConstantValue::I16(-1),
            ConstantValue::U16(1),
            ConstantValue::I32(-1),
            ConstantValue::U32(1),
            ConstantValue::I64(-1),
            ConstantValue::U64(1),
            ConstantValue::f32(1.0),
            ConstantValue::Half(0x3c00),
        ];
        for value in values {
            let mut bytes = Vec::new();
            value.encode_into(&mut bytes);
            assert_eq!(bytes.len(), value.constant_type().size(), "{value:?}");
        }
    }

    #[test]
    fn metal_type_names_are_distinct() {
        let types = [
            ConstantType::Bool,
            ConstantType::I8,
            ConstantType::U8,
            ConstantType::I16,
            ConstantType::U16,
            ConstantType::I32,
            ConstantType::U32,
            ConstantType::I64,
            ConstantType::U64,
            ConstantType::F32,
            ConstantType::Half,
        ];
        let mut names: Vec<_> = types.iter().map(|ty| ty.metal_type_name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), types.len());
        assert!(names.iter().all(|name| name.starts_with("MTLDataType")));
    }

    #[test]
    fn half_conversion_matches_known_bit_patterns() {
        let cases: &[(f32, u16)] = &[
            (0.0, 0x0000),
            (-0.0, 0x8000),
            (1.0, 0x3c00),
            (-2.0, 0xc000),
            (0.5, 0x3800),
            (1.0 / 3.0, 0x3555),
            (65504.0, 0x7bff),
            // Rounds past the largest finite half to infinity.
            (65520.0, 0x7c00),
            (131_008.0, 0x7c00),
            // Smallest half subnormal 2^-24, and ties-to-even around it.
            (f32::from_bits(0x3380_0000), 0x0001), // 2^-24
            (f32::from_bits(0x3300_0000), 0x0000), // 2^-25, tie to even zero
            (f32::from_bits(0x3340_0000), 0x0001), // 3 * 2^-25, rounds up
            (f32::INFINITY, 0x7c00),
            (f32::NEG_INFINITY, 0xfc00),
            (f32::NAN, 0x7e00),
            // A binary32 subnormal is far below the half range.
            (f32::from_bits(1), 0x0000),
        ];
        for &(input, expected) in cases {
            assert_eq!(half_bits_from_f32(input), expected, "input {input:e}");
        }
    }
}
