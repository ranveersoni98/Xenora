// --- floating point ------------------------------------------------------------

const IE: u32 = 1;
const DE: u32 = 2;
const ZE: u32 = 4;
const OE: u32 = 8;
const UE: u32 = 16;
const PE: u32 = 32;
const DAZ: u32 = 0x40;
const FTZ: u32 = 0x8000;
const DM: u32 = 0x100;
const OM: u32 = 0x400;
const UM: u32 = 0x800;
const MASKS: u32 = 0x1f80;

/// Binary32 or binary64 (SDM 1 4.2.2).
#[derive(Clone, Copy)]
struct Format {
    bits: u32,
    precision: u32,
}

const SINGLE: Format = Format {
    bits: 32,
    precision: 24,
};
const DOUBLE: Format = Format {
    bits: 64,
    precision: 53,
};

impl Format {
    fn fraction_bits(self) -> u32 {
        self.precision - 1
    }
    fn max_exponent(self) -> i32 {
        (1 << (self.bits - self.precision - 1)) - 1
    }
    fn min_exponent(self) -> i32 {
        1 - self.max_exponent()
    }
    fn sign(self) -> u64 {
        1 << (self.bits - 1)
    }
    fn infinity(self) -> u64 {
        mask(self.bits - 1) & !mask(self.fraction_bits())
    }
    fn quiet(self) -> u64 {
        1 << (self.fraction_bits() - 1)
    }
    fn indefinite(self) -> u64 {
        self.sign() | self.infinity() | self.quiet()
    }
    fn magnitude(self, value: u64) -> u64 {
        value & !self.sign()
    }
    fn negative(self, value: u64) -> bool {
        value & self.sign() != 0
    }
    fn signed(self, negative: bool, magnitude: u64) -> u64 {
        magnitude | if negative { self.sign() } else { 0 }
    }
    fn is_nan(self, value: u64) -> bool {
        self.magnitude(value) > self.infinity()
    }
    fn is_snan(self, value: u64) -> bool {
        self.is_nan(value) && value & self.quiet() == 0
    }
    fn is_infinite(self, value: u64) -> bool {
        self.magnitude(value) == self.infinity()
    }
    fn is_zero(self, value: u64) -> bool {
        self.magnitude(value) == 0
    }
    fn is_denormal(self, value: u64) -> bool {
        let magnitude = self.magnitude(value);
        magnitude != 0 && magnitude <= mask(self.fraction_bits())
    }
    /// Finite value as significand times a power of two.
    fn split(self, value: u64) -> (u128, i32) {
        let magnitude = self.magnitude(value);
        let field = (magnitude >> self.fraction_bits()) as i32;
        let fraction = u128::from(magnitude & mask(self.fraction_bits()));
        let lowest = self.min_exponent() - self.fraction_bits() as i32;
        if field == 0 {
            (fraction, lowest)
        } else {
            (fraction | 1 << self.fraction_bits(), lowest + field - 1)
        }
    }
    fn values(self) -> Vec<u64> {
        let one = (self.max_exponent() as u64) << self.fraction_bits();
        let tiny = 1 << self.fraction_bits();
        let infinity = self.infinity();
        let mut values = vec![
            0,
            1,
            2,
            tiny / 2,
            tiny - 1,
            tiny,
            tiny + 1,
            2 * tiny - 1,
            one - tiny,
            one - 1,
            one,
            one + 1,
            one + tiny / 2,
            one + tiny - 1,
            one + tiny,
            one + tiny + tiny / 2 + 1,
            one + u64::from(self.precision) * tiny,
            one - u64::from(self.precision) * tiny,
            infinity - tiny - 1,
            infinity - 1,
            infinity,
            infinity | self.quiet() | 5,
            infinity | 9,
        ];
        let negative: Vec<u64> = values.iter().map(|value| value | self.sign()).collect();
        values.extend(negative);
        values
    }
}

/// What the manual requires: the result, the flags, and the flags it leaves open.
#[derive(Clone, Copy)]
struct Outcome {
    result: u64,
    flags: u32,
    open: u32,
}

fn outcome(result: u64, flags: u32) -> Outcome {
    Outcome {
        result,
        flags,
        open: 0,
    }
}

/// `significand * 2^exponent`, where `sticky` adds a nonzero amount below the
/// last bit, rounded to the multiple of `2^lowest` the mode selects (SDM 1 4.8.4
/// Table 4-9). Returns the multiple and whether it is exact.
fn round_to(
    significand: u128,
    exponent: i32,
    sticky: bool,
    lowest: i32,
    negative: bool,
    mode: u32,
) -> (u128, bool) {
    let drop = lowest - exponent;
    if drop <= 0 {
        assert!(!sticky, "too few quotient bits");
        return (significand << -drop, true);
    }
    let (kept, rest, half) = if drop >= 127 {
        (0, significand, 1 << 126 | 1) // Every significand is far below half.
    } else {
        let kept = significand >> drop;
        (kept, significand - (kept << drop), 1 << (drop - 1))
    };
    if rest == 0 && !sticky {
        return (kept, true);
    }
    let up = match mode {
        0 => rest > half || rest == half && (sticky || kept & 1 == 1),
        1 => negative,
        2 => !negative,
        _ => false,
    };
    (kept + u128::from(up), false)
}

/// Deliver a nonzero finite exact value (SDM 1 4.9.1.4 to 4.9.1.6, 10.2.3.3).
fn deliver(
    format: Format,
    negative: bool,
    significand: u128,
    exponent: i32,
    sticky: bool,
    mxcsr: u32,
) -> Outcome {
    let mode = mxcsr >> 13 & 3;
    let precision = format.precision as i32;
    let leading = 127 - significand.leading_zeros() as i32 + exponent;
    let lowest = leading - precision + 1;
    let (unbounded, unbounded_exact) =
        round_to(significand, exponent, sticky, lowest, negative, mode);
    let carried = unbounded >> precision != 0;
    let rounded_exponent = leading + i32::from(carried);
    let tiny = rounded_exponent < format.min_exponent();
    let floor = format.min_exponent() - precision + 1;
    let lowest = lowest.max(floor);
    let (mut value, exact) = round_to(significand, exponent, sticky, lowest, negative, mode);
    let mut lowest = lowest;
    if value >> precision != 0 {
        value >>= 1;
        lowest += 1;
    }
    let inexact = if exact { 0 } else { PE };
    // Unmasked overflow and underflow set PE only if rounding to the destination
    // precision with an unbounded exponent is inexact (D.4.2.3 Tables D-16, D-17).
    let unbounded_inexact = if unbounded_exact { 0 } else { PE };
    if mxcsr & UM == 0 && tiny {
        // When only denormalizing would lose bits, D-17 leaves PE clear while
        // AMD APM 1 4.10.2.8 can be read as setting it.
        return Outcome {
            open: if unbounded_exact && !exact { PE } else { 0 },
            ..outcome(0, UE | unbounded_inexact)
        };
    }
    if mxcsr & FTZ != 0 && tiny {
        return outcome(format.signed(negative, 0), UE | PE);
    }
    if lowest + precision - 1 > format.max_exponent() {
        if mxcsr & OM == 0 {
            return outcome(0, OE | unbounded_inexact);
        }
        let to_infinity = match mode {
            0 => true,
            1 => negative,
            2 => !negative,
            _ => false,
        };
        let magnitude = format.infinity() - u64::from(!to_infinity);
        return outcome(format.signed(negative, magnitude), OE | PE);
    }
    let field = (lowest - floor) as u64;
    let magnitude = (field << format.fraction_bits()) + value as u64;
    let underflow = if tiny && !exact { UE } else { 0 };
    outcome(format.signed(negative, magnitude), inexact | underflow)
}

fn square_root(value: u128) -> u128 {
    let mut root = 0_u128;
    for bit in (0..64).rev() {
        let next = root | 1 << bit;
        if next.checked_mul(next).is_some_and(|square| square <= value) {
            root = next;
        }
    }
    root
}

/// ADD, SUB, MUL, DIV, SQRT, MIN and MAX of one lane.
fn float(op: &str, format: Format, a: u64, b: u64, mxcsr: u32) -> Outcome {
    let unary = op == "sqrt";
    let flush = |value: u64| {
        if mxcsr & DAZ != 0 && format.is_denormal(value) {
            value & format.sign()
        } else {
            value
        }
    };
    let (a, b) = (flush(a), flush(b));
    let denormal = if format.is_denormal(b) || !unary && format.is_denormal(a) {
        DE
    } else {
        0
    };
    if matches!(op, "min" | "max") {
        // SDM 2B MINSS/MAXSS and 1 11.5.2.1 Table 11-1.
        if format.is_nan(a) || format.is_nan(b) {
            return outcome(b, IE);
        }
        let order = |value: u64| {
            let magnitude = i128::from(format.magnitude(value));
            if format.negative(value) {
                -magnitude
            } else {
                magnitude
            }
        };
        let take_first = if op == "min" {
            order(a) < order(b)
        } else {
            order(a) > order(b)
        };
        return outcome(if take_first { a } else { b }, denormal);
    }
    // SDM 1 4.8.3.5 Table 4-8 and D.4.2.2 Tables D-1 and D-10. NaN operands come
    // before a denormal operand in the priority list of 4.9.2.
    let operands: &[u64] = if unary { &[b] } else { &[a, b] };
    if let Some(&nan) = operands.iter().find(|&&value| format.is_nan(value)) {
        let signaling = operands.iter().any(|&value| format.is_snan(value));
        return outcome(nan | format.quiet(), if signaling { IE } else { 0 });
    }
    let invalid = outcome(format.indefinite(), IE);
    let sign_a = format.negative(a);
    let sign_b = format.negative(b) != (op == "sub");
    let product_sign = format.negative(a) != format.negative(b);
    let (infinite_a, infinite_b) = (format.is_infinite(a), format.is_infinite(b));
    let (zero_a, zero_b) = (format.is_zero(a), format.is_zero(b));
    let with_denormal = |mut result: Outcome| {
        // An unmasked pre-computation exception hides later ones (11.5.3.2).
        if mxcsr & DM == 0 && denormal != 0 {
            result.flags = 0;
            result.open = 0;
        }
        result.flags |= denormal;
        result
    };
    let (ma, ea) = format.split(a);
    let (mb, eb) = format.split(b);
    match op {
        "add" | "sub" => {
            if infinite_a && infinite_b && sign_a != sign_b {
                return invalid;
            }
            if infinite_a || infinite_b {
                let negative = if infinite_a { sign_a } else { sign_b };
                return with_denormal(outcome(format.signed(negative, format.infinity()), 0));
            }
            // Keep 60 guard bits; anything further down is sticky.
            let (high, low) = if (mb == 0 || ea >= eb) && ma != 0 {
                ((ma, ea, sign_a), (mb, eb, sign_b))
            } else {
                ((mb, eb, sign_b), (ma, ea, sign_a))
            };
            let (guarded, base) = (high.0 << 60, high.1 - 60);
            let distance = low.1 - base;
            let (aligned, lost) = if low.0 == 0 {
                (0, false)
            } else if distance >= 0 {
                (low.0 << distance, false)
            } else if distance > -127 {
                let kept = low.0 >> -distance;
                (kept, kept << -distance != low.0)
            } else {
                (0, true)
            };
            let (negative, sum, sticky) = if high.2 == low.2 {
                (high.2, guarded + aligned, lost)
            } else if guarded >= aligned {
                // Borrow the sticky remainder from the exact difference.
                (high.2, guarded - aligned - u128::from(lost), lost)
            } else {
                assert!(!lost);
                (low.2, aligned - guarded, false)
            };
            if sum == 0 && !sticky {
                let negative = if zero_a && zero_b && sign_a == sign_b {
                    sign_a
                } else {
                    mxcsr >> 13 & 3 == 1
                };
                return with_denormal(outcome(format.signed(negative, 0), 0));
            }
            with_denormal(deliver(format, negative, sum, base, sticky, mxcsr))
        }
        "mul" => {
            if infinite_a && zero_b || zero_a && infinite_b {
                return invalid;
            }
            if infinite_a || infinite_b {
                return with_denormal(outcome(format.signed(product_sign, format.infinity()), 0));
            }
            if zero_a || zero_b {
                return with_denormal(outcome(format.signed(product_sign, 0), 0));
            }
            with_denormal(deliver(
                format,
                product_sign,
                ma * mb,
                ea + eb,
                false,
                mxcsr,
            ))
        }
        "div" => {
            if infinite_a && infinite_b || zero_a && zero_b {
                return invalid;
            }
            if infinite_a {
                return with_denormal(outcome(format.signed(product_sign, format.infinity()), 0));
            }
            if zero_b {
                return Outcome {
                    result: format.signed(product_sign, format.infinity()),
                    flags: ZE,
                    open: DE,
                };
            }
            if infinite_b || zero_a {
                return with_denormal(outcome(format.signed(product_sign, 0), 0));
            }
            let up = ma.leading_zeros() as i32 - 2;
            let dividend = ma << up;
            let exact = dividend.is_multiple_of(mb);
            with_denormal(deliver(
                format,
                product_sign,
                dividend / mb,
                ea - up - eb,
                !exact,
                mxcsr,
            ))
        }
        "sqrt" => {
            if zero_b {
                return outcome(b, 0);
            }
            if format.negative(b) {
                return Outcome {
                    open: DE,
                    ..invalid
                };
            }
            if infinite_b {
                return outcome(b, 0);
            }
            let mut up = mb.leading_zeros() as i32 - 2;
            up -= (eb - up) & 1;
            let radicand = mb << up;
            let root = square_root(radicand);
            with_denormal(deliver(
                format,
                false,
                root,
                (eb - up) / 2,
                root * root != radicand,
                mxcsr,
            ))
        }
        _ => panic!("{op}"),
    }
}

/// CVTSD2SS and CVTSS2SD (SDM 1 D.4.2.2 Tables D-11 and D-12).
fn convert_format(from: Format, to: Format, value: u64, mxcsr: u32) -> Outcome {
    if from.is_nan(value) {
        let fraction = value & mask(from.fraction_bits());
        let moved = if to.bits > from.bits {
            fraction << (to.fraction_bits() - from.fraction_bits())
        } else {
            fraction >> (from.fraction_bits() - to.fraction_bits())
        };
        let result = to.signed(from.negative(value), to.infinity() | to.quiet() | moved);
        return outcome(result, if from.is_snan(value) { IE } else { 0 });
    }
    let negative = from.negative(value);
    if from.is_infinite(value) {
        return outcome(to.signed(negative, to.infinity()), 0);
    }
    let denormal = from.is_denormal(value);
    if from.is_zero(value) || denormal && mxcsr & DAZ != 0 {
        return outcome(to.signed(negative, 0), 0);
    }
    let (significand, exponent) = from.split(value);
    let mut result = deliver(to, negative, significand, exponent, false, mxcsr);
    if denormal {
        if mxcsr & DM == 0 {
            (result.flags, result.open) = (0, 0);
        }
        result.flags |= DE;
    }
    result
}

/// CVT(T)SS2SI and CVT(T)SD2SI (SDM 2A; no denormal exception, 1 11.5.2.2).
fn convert_integer(format: Format, value: u64, bits: u32, mode: u32, daz: bool) -> Outcome {
    let indefinite = outcome(1 << (bits - 1), IE);
    if format.is_nan(value) || format.is_infinite(value) {
        return indefinite;
    }
    if format.is_zero(value) || daz && format.is_denormal(value) {
        return outcome(0, 0);
    }
    let negative = format.negative(value);
    let (significand, exponent) = format.split(value);
    if exponent > 64 {
        return indefinite;
    }
    let (magnitude, exact) = round_to(significand, exponent, false, 0, negative, mode);
    let limit = 1_u128 << (bits - 1);
    if magnitude > limit - u128::from(!negative) {
        return indefinite;
    }
    let result = if negative {
        (magnitude as u64).wrapping_neg()
    } else {
        magnitude as u64
    };
    outcome(result & mask(bits), if exact { 0 } else { PE })
}

/// Whether the manual requires #XM for these flags under `mxcsr`.
fn must_fault(flags: u32, mxcsr: u32) -> bool {
    flags & !(mxcsr >> 7) & 0x3f != 0
}

/// Compares both engines with `want` for an instruction writing XMM1 or RAX.
fn expect_float(
    bench: &mut Bench,
    what: &str,
    cpu: &CpuState,
    want: Outcome,
    write: impl Fn(&mut CpuState, u64),
) {
    let faults = must_fault(want.flags, cpu.mxcsr.0);
    if !faults && must_fault(want.open, cpu.mxcsr.0) {
        return; // The manual leaves open whether this raises #XM.
    }
    let mut wanted = cpu.clone();
    if !faults {
        write(&mut wanted, want.result);
    }
    let flags = cpu.mxcsr.0 | want.flags;
    for engine in [Engine::Interpreter, Engine::Dbt] {
        let (mut got, exit) = match engine {
            Engine::Interpreter => run(engine, cpu, &mut bench.memory),
            _ => run_dbt(&mut bench.dbt, cpu, &mut bench.memory, BUDGET),
        };
        let exit_wanted = if faults {
            ExitReason::SimdException
        } else {
            ExitReason::Halt
        };
        let seen = got.mxcsr.0;
        if !faults {
            got.rip = wanted.rip;
        }
        got.mxcsr = wanted.mxcsr;
        if exit != exit_wanted || (seen ^ flags) & !want.open != 0 || got != wanted {
            panic!(
                "{what} on {engine:?}: xmm1={:x} xmm2={:x} rax={:x} mxcsr={:x}\n got {exit:?} xmm1={:x} rax={:x} rip={:x} mxcsr={seen:x}\nwant {exit_wanted:?} xmm1={:x} rax={:x} rip={:x} mxcsr={flags:x} (open {:x})",
                cpu.xmm[1],
                cpu.xmm[2],
                cpu.gpr[0],
                cpu.mxcsr.0,
                got.xmm[1],
                got.gpr[0],
                got.rip,
                wanted.xmm[1],
                wanted.gpr[0],
                wanted.rip,
                want.open
            );
        }
        bench.runs += 1;
    }
}

fn low(format: Format, base: u128, value: u64) -> u128 {
    base & !u128::from(mask(format.bits)) | u128::from(value)
}

/// Every rounding mode with and without FTZ and DAZ, all masked and all unmasked,
/// and each exception unmasked alone.
fn mxcsr_values() -> Vec<u32> {
    let mut values = Vec::new();
    for mode in 0..4 {
        for flush in [0, FTZ, DAZ, FTZ | DAZ] {
            for masks in [MASKS, 0] {
                values.push(masks | mode << 13 | flush);
            }
        }
        for flush in [0, FTZ | DAZ] {
            for only in 7..13 {
                values.push(MASKS & !(1 << only) | mode << 13 | flush);
            }
        }
    }
    values
}

#[test]
fn scalar_float_sweep_matches_exact_rounding() {
    let mut runs = 0;
    for (op, forms) in FLOAT {
        for (hex, format) in forms.iter().zip([SINGLE, DOUBLE]) {
            let mut bench = Bench::new(hex);
            for a in format.values() {
                for b in format.values() {
                    for mxcsr in mxcsr_values() {
                        let mut cpu = initial_cpu();
                        cpu.mxcsr = Mxcsr(mxcsr);
                        cpu.xmm[1] = low(format, cpu.xmm[1], a);
                        cpu.xmm[2] = low(format, cpu.xmm[2], b);
                        let want = float(op, format, a, b, mxcsr);
                        let what = format!("{op} {}", format.bits);
                        expect_float(&mut bench, &what, &cpu, want, |cpu, result| {
                            cpu.xmm[1] = low(format, cpu.xmm[1], result);
                        });
                    }
                }
            }
            runs += bench.runs;
        }
    }
    println!("{runs} engine runs");
}

#[test]
fn float_conversion_sweep_matches_exact_rounding() {
    const TO_INTEGER: [(&str, Format, u32, bool); 8] = [
        ("f30f2dc2", SINGLE, 32, false),
        ("f3480f2dc2", SINGLE, 64, false),
        ("f20f2dc2", DOUBLE, 32, false),
        ("f2480f2dc2", DOUBLE, 64, false),
        ("f30f2cc2", SINGLE, 32, true),
        ("f3480f2cc2", SINGLE, 64, true),
        ("f20f2cc2", DOUBLE, 32, true),
        ("f2480f2cc2", DOUBLE, 64, true),
    ];
    const FROM_INTEGER: [(&str, Format, u32); 4] = [
        ("f30f2ac8", SINGLE, 32),
        ("f3480f2ac8", SINGLE, 64),
        ("f20f2ac8", DOUBLE, 32),
        ("f2480f2ac8", DOUBLE, 64),
    ];
    let mut runs = 0;
    for (hex, from, to) in [("f20f5aca", DOUBLE, SINGLE), ("f30f5aca", SINGLE, DOUBLE)] {
        let mut bench = Bench::new(hex);
        let mut values = from.values();
        // Doubles around the ends of the single range and its halfway points.
        if from.bits == 64 {
            for exponent in [-151, -150, -149, -127, -126, 0, 127, 128] {
                let power = ((1023 + exponent) as u64) << 52;
                for offset in [
                    0,
                    1,
                    1 << 28,
                    1 << 29,
                    3 << 28,
                    mask(52),
                    mask(52) - mask(28),
                ] {
                    values.extend([power + offset, (power + offset) | (1 << 63)]);
                }
            }
        }
        for value in values {
            for mxcsr in mxcsr_values() {
                let mut cpu = initial_cpu();
                cpu.mxcsr = Mxcsr(mxcsr);
                cpu.xmm[2] = low(from, cpu.xmm[2], value);
                let want = convert_format(from, to, value, mxcsr);
                expect_float(&mut bench, hex, &cpu, want, |cpu, result| {
                    cpu.xmm[1] = low(to, cpu.xmm[1], result);
                });
            }
        }
        runs += bench.runs;
    }
    for (hex, format, bits, truncate) in TO_INTEGER {
        let mut bench = Bench::new(hex);
        let mut values = format.values();
        let bias = format.max_exponent();
        for exponent in [-1, 0, 1, 30, 31, 32, 51, 52, 62, 63, 64] {
            let power = ((bias + exponent) as u64) << format.fraction_bits();
            for offset in [0, 1, mask(format.fraction_bits()), format.quiet()] {
                values.extend([power + offset, (power + offset) | format.sign()]);
            }
            values.extend([power - 1, (power - 1) | format.sign()]);
        }
        for value in values {
            for mxcsr in mxcsr_values() {
                let mut cpu = initial_cpu();
                cpu.mxcsr = Mxcsr(mxcsr);
                cpu.xmm[2] = low(format, cpu.xmm[2], value);
                let mode = if truncate { 3 } else { mxcsr >> 13 & 3 };
                let want = convert_integer(format, value, bits, mode, mxcsr & DAZ != 0);
                expect_float(&mut bench, hex, &cpu, want, |cpu, result| {
                    cpu.gpr[0] = result;
                });
            }
        }
        runs += bench.runs;
    }
    for (hex, format, bits) in FROM_INTEGER {
        let mut bench = Bench::new(hex);
        let mut values = boundary_values(bits);
        for shift in 20..bits {
            for offset in [0, 1, 2, 3] {
                let value = (1_u64 << shift | offset) & mask(bits);
                values.extend([
                    value,
                    value.wrapping_neg() & mask(bits),
                    !value & mask(bits),
                ]);
            }
        }
        for value in values {
            for mxcsr in mxcsr_values() {
                let mut cpu = initial_cpu();
                cpu.mxcsr = Mxcsr(mxcsr);
                cpu.gpr[0] = dirty(value, bits);
                let exact = signed(value, bits);
                let want = if exact == 0 {
                    outcome(0, 0)
                } else {
                    deliver(format, exact < 0, exact.unsigned_abs(), 0, false, mxcsr)
                };
                expect_float(&mut bench, hex, &cpu, want, |cpu, result| {
                    cpu.xmm[1] = low(format, cpu.xmm[1], result);
                });
            }
        }
        runs += bench.runs;
    }
    println!("{runs} engine runs");
}

/// COMISx, UCOMISx and all eight CMPSx predicates.
#[test]
fn float_comparison_sweep_matches_the_manual() {
    const ORDERED: [(&str, Format, bool); 4] = [
        ("0f2fca", SINGLE, true),
        ("0f2eca", SINGLE, false),
        ("660f2fca", DOUBLE, true),
        ("660f2eca", DOUBLE, false),
    ];
    let mut runs = 0;
    let mut programs: Vec<(String, Format, bool, Option<u8>)> = ORDERED
        .iter()
        .map(|&(hex, format, signals)| (hex.to_string(), format, signals, None))
        .collect();
    for predicate in 0..8 {
        // LT, LE, NLT and NLE signal on quiet NaNs (SDM 1 11.5.2.1).
        let signals = matches!(predicate, 1 | 2 | 5 | 6);
        for (hex, format) in [("f30fc2ca", SINGLE), ("f20fc2ca", DOUBLE)] {
            let hex = format!("{hex}{predicate:02x}");
            programs.push((hex, format, signals, Some(predicate)));
        }
    }
    for (hex, format, signals, predicate) in programs {
        let mut bench = Bench::new(&hex);
        for a in format.values() {
            for b in format.values() {
                for mxcsr in mxcsr_values() {
                    let mut cpu = initial_cpu();
                    cpu.mxcsr = Mxcsr(mxcsr);
                    cpu.xmm[1] = low(format, cpu.xmm[1], a);
                    cpu.xmm[2] = low(format, cpu.xmm[2], b);
                    set_flags(&mut cpu.flags, OF | SF | AF);
                    let (flags, relation) = compare(format, a, b, signals, mxcsr);
                    let want = outcome(0, flags);
                    expect_float(&mut bench, &hex, &cpu, want, |cpu, _| match predicate {
                        None => set_flags(
                            &mut cpu.flags,
                            match relation {
                                Relation::Unordered => ZF | PF | CF,
                                Relation::Greater => 0,
                                Relation::Less => CF,
                                Relation::Equal => ZF,
                            },
                        ),
                        Some(predicate) => {
                            let base = match predicate & 3 {
                                0 => relation == Relation::Equal,
                                1 => relation == Relation::Less,
                                2 => matches!(relation, Relation::Less | Relation::Equal),
                                _ => relation == Relation::Unordered,
                            };
                            let yes = base != (predicate >= 4);
                            let lane = if yes { mask(format.bits) } else { 0 };
                            cpu.xmm[1] = low(format, cpu.xmm[1], lane);
                        }
                    });
                }
            }
        }
        runs += bench.runs;
    }
    println!("{runs} engine runs");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Relation {
    Unordered,
    Less,
    Equal,
    Greater,
}

fn compare(format: Format, a: u64, b: u64, signals: bool, mxcsr: u32) -> (u32, Relation) {
    if format.is_nan(a) || format.is_nan(b) {
        let invalid = signals || format.is_snan(a) || format.is_snan(b);
        return (if invalid { IE } else { 0 }, Relation::Unordered);
    }
    let daz = mxcsr & DAZ != 0;
    let order = |value: u64| {
        let magnitude = if daz && format.is_denormal(value) {
            0
        } else {
            i128::from(format.magnitude(value))
        };
        if format.negative(value) {
            -magnitude
        } else {
            magnitude
        }
    };
    let denormal = !daz && (format.is_denormal(a) || format.is_denormal(b));
    let relation = match order(a).cmp(&order(b)) {
        std::cmp::Ordering::Less => Relation::Less,
        std::cmp::Ordering::Equal => Relation::Equal,
        std::cmp::Ordering::Greater => Relation::Greater,
    };
    (if denormal { DE } else { 0 }, relation)
}

