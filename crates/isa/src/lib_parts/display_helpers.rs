/// Formats an SGPR destination with LLVM's names for special registers.
struct ScalarDestination(u8);

impl fmt::Display for ScalarDestination {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            106 => formatter.write_str("vcc_lo"),
            107 => formatter.write_str("vcc_hi"),
            124 => formatter.write_str("m0"),
            126 => formatter.write_str("exec_lo"),
            127 => formatter.write_str("exec_hi"),
            register => write!(formatter, "s{register}"),
        }
    }
}

/// Appends the LLVM-style VOP3P modifiers in their canonical order:
/// `op_sel:[...] op_sel_hi:[...] neg_lo:[...] neg_hi:[...] clamp`.
fn write_packed_modifiers(
    formatter: &mut fmt::Formatter<'_>,
    select: PackedSelect,
    low_neg: u8,
    high_neg: u8,
    sources: usize,
) -> fmt::Result {
    let mask = (1u8 << sources) - 1;
    let list = |mask: u8| {
        let mut text = String::new();
        for source in 0..sources {
            if source > 0 {
                text.push(',');
            }
            text.push(if mask & (1 << source) != 0 { '1' } else { '0' });
        }
        text
    };
    if select.low != 0 {
        write!(formatter, " op_sel:[{}]", list(select.low))?;
    }
    if select.high & mask != mask {
        write!(formatter, " op_sel_hi:[{}]", list(select.high))?;
    }
    if low_neg != 0 {
        write!(formatter, " neg_lo:[{}]", list(low_neg))?;
    }
    if high_neg != 0 {
        write!(formatter, " neg_hi:[{}]", list(high_neg))?;
    }
    if select.clamp {
        formatter.write_str(" clamp")?;
    }
    Ok(())
}

