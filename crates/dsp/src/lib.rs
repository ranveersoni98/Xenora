// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded operations on contiguous audio samples.

#[cfg(target_os = "macos")]
#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vDSP_vsmulD(a: *const f64, ia: isize, gain: *const f64, out: *mut f64, io: isize, n: usize);
    fn vDSP_vaddD(
        a: *const f64,
        ia: isize,
        b: *const f64,
        ib: isize,
        out: *mut f64,
        io: isize,
        n: usize,
    );
}

/// Scale a contiguous bus in place.
pub fn scale(bus: &mut [f64], gain: f64) {
    if gain == 1.0 || bus.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: vDSP supports in-place scaling. The exclusive slice covers n doubles.
    unsafe {
        vDSP_vsmulD(bus.as_ptr(), 1, &gain, bus.as_mut_ptr(), 1, bus.len())
    }
    #[cfg(not(target_os = "macos"))]
    for v in bus {
        *v *= gain;
    }
}

/// Add one equally sized bus to another.
pub fn add(bus: &mut [f64], src: &[f64]) {
    assert_eq!(bus.len(), src.len());
    if bus.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: unit-stride vectors have equal lengths. Only the destination aliases input A.
    unsafe {
        vDSP_vaddD(
            bus.as_ptr(),
            1,
            src.as_ptr(),
            1,
            bus.as_mut_ptr(),
            1,
            bus.len(),
        )
    }
    #[cfg(not(target_os = "macos"))]
    for (v, s) in bus.iter_mut().zip(src) {
        *v += s;
    }
}

/// Widen single-precision samples before applying gain. Separate multiply
/// and add preserve the mixer's rounding at both operations: the widening is
/// exact, then one rounded multiply and one rounded add. Rust does not
/// contract those into a fused multiply-add, so the fused loop below is
/// bit-exact with the previous widen/scale/add sequence while reading the
/// input once and using no scratch buffer.
pub fn accumulate(bus: &mut [f64], src: &[f32], gain: f64) {
    assert_eq!(bus.len(), src.len());
    // A unit gain skips the multiply, exactly as `scale` did.
    if gain == 1.0 {
        for (out, input) in bus.iter_mut().zip(src) {
            *out += f64::from(*input);
        }
        return;
    }
    for (out, input) in bus.iter_mut().zip(src) {
        *out += f64::from(*input) * gain;
    }
}

#[test]
fn exact_mixing_across_vector_and_scratch_boundaries() {
    for n in [0, 1, 63, 64, 511, 512, 513, 1027] {
        let input: Vec<_> = (0..n).map(|i| i as f32 / 79.0 - 3.5).collect();
        let mut bus = vec![0.23; n];
        accumulate(&mut bus, &input, -0.731);
        for (sample, x) in bus.iter().zip(input) {
            assert_eq!(*sample, 0.23 + f64::from(x) * -0.731);
        }
    }
}

/// Bit-exact comparison against the two-step reference: exact widening, one
/// rounded multiply, one rounded add. Covers the old 512-sample scratch
/// boundary, subnormals, signed zeros and a unit gain (which skips the
/// multiply). NaN payloads are excluded because they are not part of the
/// mixer's contract.
#[test]
fn accumulate_is_bit_exact_for_finite_inputs() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for n in [0, 1, 3, 511, 512, 513, 1024] {
        let input: Vec<f32> = (0..n)
            .map(|i| match i % 5 {
                0 => 0.0,
                1 => -0.0,
                2 => f32::from_bits((next() % 0x0080_0000) as u32), // subnormal
                3 => (next() as f64 / u64::MAX as f64 * 1e9) as f32,
                _ => (next() as i64 as f64 / 1e6) as f32,
            })
            .collect();
        for gain in [1.0, -0.731, 0.0, 0.5, -1.0, 1e-300] {
            let mut bus: Vec<f64> = (0..n).map(|i| (i as f64 - 7.0) / 13.0).collect();
            let original = bus.clone();
            accumulate(&mut bus, &input, gain);
            for (i, got) in bus.iter().enumerate() {
                let widened = f64::from(input[i]);
                let want = if gain == 1.0 {
                    original[i] + widened
                } else {
                    original[i] + widened * gain
                };
                assert_eq!(
                    got.to_bits(),
                    want.to_bits(),
                    "n={n} gain={gain} index={i} input={:e}",
                    input[i]
                );
            }
        }
    }
}

#[test]
fn scale_matches_scalar_multiplication() {
    for n in [0, 1, 2, 31, 512, 513] {
        let original: Vec<_> = (0..n).map(|i| i as f64 * 0.125 - 7.0).collect();
        let mut bus = original.clone();
        scale(&mut bus, 1.0);
        assert_eq!(bus, original, "unit gain must be an exact no-op");
        scale(&mut bus, -0.375);
        for (scaled, value) in bus.iter().zip(&original) {
            assert_eq!(*scaled, value * -0.375);
        }
    }
}

#[test]
fn add_matches_scalar_addition() {
    for n in [0, 1, 17, 512, 1025] {
        let a: Vec<_> = (0..n).map(|i| i as f64 / 3.0).collect();
        let b: Vec<_> = (0..n).map(|i| 1.5 - i as f64 / 7.0).collect();
        let mut bus = a.clone();
        add(&mut bus, &b);
        for (sum, (x, y)) in bus.iter().zip(a.iter().zip(&b)) {
            assert_eq!(*sum, x + y);
        }
    }
}
