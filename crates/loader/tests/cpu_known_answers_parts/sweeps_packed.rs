/// Deterministic operands: xorshift64* with a fixed seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Lanes drawn half from range ends and half at random.
    fn vector(&mut self) -> u128 {
        const ENDS: [u64; 8] = [0, 1, 0x7f, 0x80, 0xff, 0x7fff, 0x8000, 0xffff];
        let mut whole = 0;
        for _ in 0..8 {
            let pick = self.next();
            let lane = if pick & 1 == 0 {
                ENDS[(pick >> 8) as usize % ENDS.len()]
            } else {
                pick >> 16 & 0xffff
            };
            whole = whole << 16 | u128::from(lane);
        }
        whole
    }
}

fn lane(value: u128, bits: u32, index: u32) -> u64 {
    (value >> (bits * index)) as u64 & mask(bits)
}

fn each(bits: u32, f: impl Fn(u32) -> u64) -> u128 {
    (0..128 / bits).fold(0, |whole, index| {
        whole | u128::from(f(index) & mask(bits)) << (bits * index)
    })
}

fn clamp(value: i128, low: i128, high: i128) -> u64 {
    value.clamp(low, high) as u64
}

/// Two-operand SSE2 integer instructions, lane by lane from the Operation text
/// of their entries in SDM 2B. `a` is the destination.
fn packed(op: &str, a: u128, b: u128) -> u128 {
    let bits = match op.as_bytes()[op.len() - 1] {
        b'b' => 8,
        b'w' => 16,
        b'd' => 32,
        _ => 64,
    };
    let ones = |yes: bool| if yes { u64::MAX } else { 0 };
    let wide = |value: u128, n: u32, i: u32| signed(lane(value, n, i), n);
    let unsigned = |value: u128, n: u32, i: u32| i128::from(lane(value, n, i));
    let map = |f: &dyn Fn(i128, i128) -> u64| each(bits, |i| f(wide(a, bits, i), wide(b, bits, i)));
    let umap = |f: &dyn Fn(i128, i128) -> u64| {
        each(bits, |i| f(unsigned(a, bits, i), unsigned(b, bits, i)))
    };
    let (low, high) = (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1);
    let top = i128::from(mask(bits));
    // Shift counts are the whole low quadword of the source.
    let count = b as u64;
    let shift_right_arithmetic = || {
        let by = count.min(u64::from(bits) - 1);
        each(bits, |i| (wide(a, bits, i) >> by) as u64)
    };
    let shifted = |f: &dyn Fn(u64) -> u64| {
        each(bits, |i| {
            if count >= u64::from(bits) {
                0
            } else {
                f(lane(a, bits, i))
            }
        })
    };
    let unpack =
        |n: u32, from: u32| each(n, |i| lane(if i % 2 == 0 { a } else { b }, n, from + i / 2));
    let pack_to = |n: u32, low: i128, high: i128| {
        let lanes = 128 / (2 * n);
        each(n, |i| {
            let source = if i < lanes { a } else { b };
            clamp(wide(source, 2 * n, i % lanes), low, high)
        })
    };
    match op {
        "paddb" | "paddw" | "paddd" | "paddq" => map(&|x, y| (x + y) as u64),
        "psubb" | "psubw" | "psubd" | "psubq" => map(&|x, y| (x - y) as u64),
        "paddsb" | "paddsw" => map(&|x, y| clamp(x + y, low, high)),
        "psubsb" | "psubsw" => map(&|x, y| clamp(x - y, low, high)),
        "paddusb" | "paddusw" => umap(&|x, y| clamp(x + y, 0, top)),
        "psubusb" | "psubusw" => umap(&|x, y| clamp(x - y, 0, top)),
        "pmullw" => map(&|x, y| (x * y) as u64),
        "pmulhw" => map(&|x, y| ((x * y) >> 16) as u64),
        "pmulhuw" => umap(&|x, y| ((x * y) >> 16) as u64),
        "pmuludq" => each(64, |i| lane(a, 32, 2 * i) * lane(b, 32, 2 * i)),
        "pmaddwd" => each(32, |i| {
            let product = |n| wide(a, 16, n) * wide(b, 16, n);
            (product(2 * i) + product(2 * i + 1)) as u64
        }),
        "psadbw" => each(64, |i| {
            (8 * i..8 * i + 8)
                .map(|n| lane(a, 8, n).abs_diff(lane(b, 8, n)))
                .sum()
        }),
        "pavgb" | "pavgw" => umap(&|x, y| ((x + y + 1) >> 1) as u64),
        "pminub" => umap(&|x, y| x.min(y) as u64),
        "pmaxub" => umap(&|x, y| x.max(y) as u64),
        "pminsw" => map(&|x, y| x.min(y) as u64),
        "pmaxsw" => map(&|x, y| x.max(y) as u64),
        "pcmpeqb" | "pcmpeqw" | "pcmpeqd" => map(&|x, y| ones(x == y)),
        "pcmpgtb" | "pcmpgtw" | "pcmpgtd" => map(&|x, y| ones(x > y)),
        "pand" => a & b,
        "pandn" => !a & b,
        "por" => a | b,
        "pxor" => a ^ b,
        "psllw" | "pslld" | "psllq" => shifted(&|x| x << count),
        "psrlw" | "psrld" | "psrlq" => shifted(&|x| x >> count),
        "psraw" | "psrad" => shift_right_arithmetic(),
        "packsswb" => pack_to(8, -128, 127),
        "packssdw" => pack_to(16, -32768, 32767),
        "packuswb" => pack_to(8, 0, 255),
        "punpcklbw" => unpack(8, 0),
        "punpcklwd" => unpack(16, 0),
        "punpckldq" => unpack(32, 0),
        "punpcklqdq" => unpack(64, 0),
        "punpckhbw" => unpack(8, 8),
        "punpckhwd" => unpack(16, 4),
        "punpckhdq" => unpack(32, 2),
        "punpckhqdq" => unpack(64, 1),
        _ => panic!("{op}"),
    }
}

/// Immediate shifts and shuffles of SDM 2B.
fn packed_immediate(op: &str, a: u128, b: u128, imm: u8) -> u128 {
    let field = |i: u32| u32::from(imm >> (2 * (i % 4)) & 3);
    match op {
        "pslldq" if imm > 15 => 0,
        "psrldq" if imm > 15 => 0,
        "pslldq" => a << (8 * u32::from(imm)),
        "psrldq" => a >> (8 * u32::from(imm)),
        "pshufd" => each(32, |i| lane(b, 32, field(i))),
        "pshuflw" => each(16, |i| lane(b, 16, if i < 4 { field(i) } else { i })),
        "pshufhw" => each(16, |i| lane(b, 16, if i < 4 { i } else { 4 + field(i) })),
        "shufps" => each(32, |i| lane(if i < 2 { a } else { b }, 32, field(i))),
        "shufpd" => each(64, |i| {
            lane(if i < 1 { a } else { b }, 64, u32::from(imm >> i & 1))
        }),
        _ => packed(op, a, u128::from(imm)),
    }
}

/// Runs one XMM1, XMM2 instruction in both engines and compares the whole state.
fn expect_vector(bench: &mut Bench, what: &str, cpu: &CpuState, wanted: &CpuState) {
    for engine in [Engine::Interpreter, Engine::Dbt] {
        let (mut got, exit) = match engine {
            Engine::Interpreter => run(engine, cpu, &mut bench.memory),
            _ => run_dbt(&mut bench.dbt, cpu, &mut bench.memory, BUDGET),
        };
        assert_eq!(exit, ExitReason::Halt, "{what} on {engine:?}");
        got.rip = wanted.rip;
        if got != *wanted {
            panic!(
                "{what} on {engine:?}: xmm1={:032x} xmm2={:032x} mxcsr={:x}\n got xmm1={:032x} rax={:x} mxcsr={:x} flags={}\nwant xmm1={:032x} rax={:x} mxcsr={:x} flags={}",
                cpu.xmm[1],
                cpu.xmm[2],
                cpu.mxcsr.0,
                got.xmm[1],
                got.gpr[0],
                got.mxcsr.0,
                show_flags(get_flags(&got.flags), ALL_FLAGS),
                wanted.xmm[1],
                wanted.gpr[0],
                wanted.mxcsr.0,
                show_flags(get_flags(&wanted.flags), ALL_FLAGS),
            );
        }
        bench.runs += 1;
    }
}

#[test]
fn packed_integer_sweep_matches_lane_definitions() {
    let mut runs = 0;
    let mut random = Random(0x155);
    for (op, distinct, aliased) in PACKED {
        let is_shift = op.starts_with("psll") || op.starts_with("psrl") || op.starts_with("psra");
        for (hex, alias) in [(distinct, false), (aliased, true)] {
            let mut bench = Bench::new(hex);
            for round in 0..400_u64 {
                let a = random.vector();
                let mut b = random.vector();
                if is_shift && round % 4 != 0 {
                    b = b >> 64 << 64 | u128::from(round % 70);
                }
                let mut cpu = initial_cpu();
                (cpu.xmm[1], cpu.xmm[2]) = (a, b);
                let mut wanted = cpu.clone();
                wanted.xmm[1] = packed(op, a, if alias { a } else { b });
                expect_vector(&mut bench, hex, &cpu, &wanted);
            }
            runs += bench.runs;
        }
    }
    for (op, hex) in PACKED_IMMEDIATE {
        for imm in 0..=0xff_u8 {
            let mut bench = Bench::new(&format!("{hex}{imm:02x}"));
            for _ in 0..4 {
                let mut cpu = initial_cpu();
                (cpu.xmm[1], cpu.xmm[2]) = (random.vector(), random.vector());
                let mut wanted = cpu.clone();
                wanted.xmm[1] = packed_immediate(op, cpu.xmm[1], cpu.xmm[2], imm);
                expect_vector(&mut bench, &format!("{op} {imm}"), &cpu, &wanted);
            }
            runs += bench.runs;
        }
    }
    println!("{runs} engine runs");
}

