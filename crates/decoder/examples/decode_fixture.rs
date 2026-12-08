// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    let words: Vec<u32> = std::env::args()
        .skip(1)
        .map(|a| u32::from_str_radix(a.trim_start_matches("0x"), 16).unwrap())
        .collect();
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    match xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, &bytes) {
        Ok(list) => {
            for d in list {
                println!("{:#x}: {:?}", d.offset, d.instruction);
            }
        }
        Err(e) => println!("decode error: {e:?}"),
    }
}
