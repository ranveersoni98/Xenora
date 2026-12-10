// --- multiply and divide -----------------------------------------------------

const PRODUCTS: &[(&str, [&str; 4])] = &[
    ("mul", ["f6e3", "66f7e3", "f7e3", "48f7e3"]),
    ("imul", ["f6eb", "66f7eb", "f7eb", "48f7eb"]),
    ("div", ["f6f3", "66f7f3", "f7f3", "48f7f3"]),
    ("idiv", ["f6fb", "66f7fb", "f7fb", "48f7fb"]),
];

/// RAX and RDX after a double-width result (AX, DX:AX, EDX:EAX or RDX:RAX).
fn write_pair(cpu: &mut CpuState, low: u64, high: u64, bits: u32) {
    if bits == 8 {
        cpu.gpr[0] = cpu.gpr[0] & !0xffff | low | high << 8;
    } else {
        cpu.gpr[0] = written(cpu.gpr[0], low, bits);
        cpu.gpr[2] = written(cpu.gpr[2], high, bits);
    }
}

#[test]
fn multiply_and_divide_sweep_matches_exact_arithmetic() {
    let mut runs = 0;
    for (op, forms) in PRODUCTS {
        for (hex, bits) in forms.iter().zip(WIDTHS) {
            let mut bench = Bench::new(hex);
            let values = boundary_values(bits);
            let highs: &[u64] = if op.ends_with("div") { &values } else { &[3] };
            for &high in highs {
                for &low in &values {
                    for &source in &values {
                        let mut cpu = initial_cpu();
                        cpu.gpr[3] = dirty(source, bits);
                        cpu.gpr[0] = dirty(low, bits);
                        cpu.gpr[2] = dirty(high, bits);
                        if bits == 8 {
                            cpu.gpr[0] = dirty(low, 16) & !0xff00 | (high & 0xff) << 8;
                        }
                        check_multiply_divide(&mut bench, op, &cpu, [high, low, source], bits);
                    }
                }
            }
            runs += bench.runs;
        }
    }
    println!("{runs} engine runs");
}

/// `None` is #DE: a zero divisor or a quotient outside the destination
/// (SDM 2A DIV, IDIV and Table 3-53).
fn divide(op: &str, [high, low, source]: [u64; 3], bits: u32) -> Option<(u64, u64)> {
    if source == 0 {
        return None;
    }
    let dividend = u128::from(high) << bits | u128::from(low);
    if op == "div" {
        let quotient = dividend / u128::from(source);
        let remainder = dividend % u128::from(source);
        return (quotient <= u128::from(mask(bits))).then_some((quotient as u64, remainder as u64));
    }
    let spare = 128 - 2 * bits;
    let dividend = (dividend << spare) as i128 >> spare;
    let divisor = signed(source, bits);
    let quotient = dividend.checked_div(divisor)?;
    let remainder = dividend % divisor;
    let limit = 1_i128 << (bits - 1);
    (-limit..limit)
        .contains(&quotient)
        .then_some((quotient as u64 & mask(bits), remainder as u64 & mask(bits)))
}

fn check_multiply_divide(bench: &mut Bench, op: &str, cpu: &CpuState, inputs: [u64; 3], bits: u32) {
    let [_, low, source] = inputs;
    let mut wanted = cpu.clone();
    let mut carry = None;
    let mut exit_wanted = ExitReason::Halt;
    match op {
        "mul" => {
            let product = u128::from(low) * u128::from(source);
            let (product_low, product_high) =
                (product as u64 & mask(bits), (product >> bits) as u64);
            write_pair(&mut wanted, product_low, product_high, bits);
            carry = Some(product_high != 0);
        }
        "imul" => {
            let product = signed(low, bits) * signed(source, bits);
            let product_low = product as u64 & mask(bits);
            let product_high = (product >> bits) as u64 & mask(bits);
            write_pair(&mut wanted, product_low, product_high, bits);
            carry = Some(signed(product_low, bits) != product);
        }
        _ => match divide(op, inputs, bits) {
            Some((quotient, remainder)) => {
                write_pair(&mut wanted, quotient, remainder, bits);
            }
            None => exit_wanted = ExitReason::DivideError,
        },
    }
    for engine in [Engine::Interpreter, Engine::Dbt] {
        let (mut got, exit) = match engine {
            Engine::Interpreter => run(engine, cpu, &mut bench.memory),
            _ => run_dbt(&mut bench.dbt, cpu, &mut bench.memory, BUDGET),
        };
        let what = format!("{op}{bits} {inputs:x?} on {engine:?}");
        assert_eq!(exit, exit_wanted, "{what}");
        if let Some(carry) = carry {
            assert_eq!((got.flags.cf, got.flags.of), (carry, carry), "{what}");
        }
        if exit_wanted == ExitReason::Halt {
            // MUL leaves SF, ZF, AF, PF undefined; DIV leaves all six.
            got.flags = wanted.flags;
            got.rip = wanted.rip;
        }
        assert_eq!(got, wanted, "{what}");
        bench.runs += 1;
    }
}

