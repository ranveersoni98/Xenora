#[test]
fn arithmetic_sweep_matches_status_flag_definitions() {
    let mut runs = 0;
    for (op, forms) in BINARY {
        for (hex, bits) in forms.iter().zip(WIDTHS) {
            let mut bench = Bench::new(hex);
            for a in boundary_values(bits) {
                for b in boundary_values(bits) {
                    for flags in [0, CF, ALL_FLAGS & !CF, ALL_FLAGS] {
                        let (result, new, defined) = arithmetic(op, a, b, bits, flags);
                        let rax = dirty(a, bits);
                        let want = result.map_or(rax, |result| written(rax, result, bits));
                        let what = format!("{op}{bits}");
                        bench.expect(&what, [rax, dirty(b, bits), 3], flags, want, (new, defined));
                    }
                }
            }
            runs += bench.runs;
        }
    }
    for (op, forms) in UNARY {
        for (hex, bits) in forms.iter().zip(WIDTHS) {
            let mut bench = Bench::new(hex);
            for a in boundary_values(bits) {
                for flags in [0, CF, ALL_FLAGS & !CF, ALL_FLAGS] {
                    let (result, new, defined) = arithmetic(op, a, 0, bits, flags);
                    let rax = dirty(a, bits);
                    let want = written(rax, result.expect("unary writes"), bits);
                    let what = format!("{op}{bits}");
                    bench.expect(&what, [rax, 5, 3], flags, want, (new, defined));
                }
            }
            runs += bench.runs;
        }
    }
    println!("{runs} engine runs");
}

/// Every 8-bit operand pair and carry for the additive operations.
#[test]
fn eight_bit_arithmetic_is_exhaustive() {
    for (op, forms) in BINARY.iter().take(5) {
        let mut bench = Bench::new(forms[0]);
        for a in 0..=0xff {
            for b in 0..=0xff {
                for flags in [0, CF] {
                    let (result, new, defined) = arithmetic(op, a, b, 8, flags);
                    let want = result.unwrap_or(a);
                    bench.expect(op, [a, b, 3], flags, want, (new, defined));
                }
            }
        }
        println!("{op}: {} engine runs", bench.runs);
    }
}

#[test]
fn shift_and_rotate_sweep_matches_operation_pseudocode() {
    let mut runs = 0;
    let mut refused = Vec::new();
    for (op, forms) in SHIFTS {
        for (hex, bits) in forms.iter().zip(WIDTHS) {
            let mut bench = Bench::new(hex);
            if bench.refused() {
                refused.push(format!("{op}{bits}"));
                continue;
            }
            for operand in boundary_values(bits) {
                for count in 0..=0xff {
                    for flags in [0, CF, ALL_FLAGS] {
                        let (result, new, defined) = shift(op, operand, count, bits, flags);
                        let rax = dirty(operand, bits);
                        let want = written(rax, result, bits);
                        let rcx = 0x1234_5678_9abc_de00 | u64::from(count);
                        let what = format!("{op}{bits}");
                        bench.expect(&what, [rax, 5, rcx], flags, want, (new, defined));
                    }
                }
            }
            runs += bench.runs;
        }
    }
    assert_eq!(refused, Vec::<String>::new(), "a shift form is refused");
    println!("{runs} engine runs");
}

/// SDM 2A Jcc and 2B SETcc conditions against ordinary integer comparison.
#[test]
fn conditions_match_integer_comparison() {
    // cmp rax, rbx; then SETcc [rdi+n] for O NO B AE E NE BE A S NS P NP L GE LE G.
    const CODE_HEX: &str = "4839d80f90070f9147010f9247020f9347030f9447040f9547050f9647060f9747070f9847080f9947090f9a470a0f9b470b0f9c470c0f9d470d0f9e470e0f9f470f";
    let code = hex_bytes(CODE_HEX);
    let mut dbt = new_dbt();
    for a in boundary_values(64) {
        for b in boundary_values(64) {
            let (x, y) = (a as i64, b as i64);
            let difference = a.wrapping_sub(b);
            let overflow = x.checked_sub(y).is_none();
            let even = parity_even(difference);
            let pairs = [
                overflow,
                a < b,
                a == b,
                a <= b,
                (difference as i64) < 0,
                even,
                x < y,
                x <= y,
            ];
            let wanted: Vec<u8> = pairs
                .iter()
                .flat_map(|&yes| [u8::from(yes), u8::from(!yes)])
                .collect();
            let mut cpu = initial_cpu();
            (cpu.gpr[0], cpu.gpr[3], cpu.gpr[7]) = (a, b, DATA);
            for native in [false, true] {
                let mut memory = Image::new().load(&code);
                let (_, exit) = if native {
                    run_dbt(&mut dbt, &cpu, &mut memory, BUDGET)
                } else {
                    run(Engine::Interpreter, &cpu, &mut memory)
                };
                assert_eq!(exit, ExitReason::Halt);
                let mut got = [0; 16];
                memory.read_bytes(DATA, &mut got).expect("read back");
                assert_eq!(got[..], wanted[..], "cmp {a:x}, {b:x} native={native}");
            }
        }
    }
}

