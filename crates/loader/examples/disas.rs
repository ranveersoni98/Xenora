use std::os::unix::fs::FileExt;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = &args[1];
    let start = u64::from_str_radix(args[2].trim_start_matches("0x"), 16).unwrap();
    let count: usize = args[3].parse().unwrap();
    let file = std::fs::File::open(path).unwrap();
    // .text RVA 0x1000 -> file offset 0x400; guest base 0x150000000.
    let off = |guest: u64| -> u64 { 0x400 + (guest - 0x150000000 - 0x1000) };
    let mut rip = start;
    for _ in 0..count {
        let mut bytes = Vec::new();
        for i in 0..15u64 {
            let mut b = [0u8; 1];
            file.read_exact_at(&mut b, off(rip + i)).unwrap();
            bytes.push(b[0]);
        }
        match xenora_loader::x86_decode::decode(rip, |at| {
            let i = at - rip;
            bytes.get(i as usize).copied().ok_or(())
        }) {
            Ok(insn) => {
                println!(
                    "{:x}: {:02x?} {} op={:?} enc={:?} size={} vex={:?} lock={} rep={} native={}",
                    rip,
                    &bytes[..insn.len as usize],
                    insn.name(),
                    insn.op,
                    insn.encoding,
                    insn.size,
                    insn.vex.is_some(),
                    insn.lock,
                    insn.rep,
                    xenora_loader::dbt::is_native(&insn)
                );
                rip += u64::from(insn.len);
            }
            Err(e) => {
                println!("{rip:x}: decode error {e:?}");
                break;
            }
        }
    }
}
