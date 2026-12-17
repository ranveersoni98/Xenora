// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_decoder::Architecture;
use xenora_shader::{phoenix_v27_pointer_extents, phoenix_v33b_graphics_code};

#[test]
fn zz_probe_dump() {
    // Synthetic stage sources sit beside these binaries. Their exports
    // occupy two words and neither stage reads descriptor pointers.
    let stages: [(&str, &[u8], &[usize]); 2] = [
        (
            "vertex",
            include_bytes!("../../../fixtures/rdna2/x9-constant-vs.bin"),
            &[0, 8],
        ),
        (
            "pixel",
            include_bytes!("../../../fixtures/rdna2/x9-constant-ps.bin"),
            &[0, 4, 8, 16],
        ),
    ];
    for (name, bytes, offsets) in stages {
        let mut padded = bytes.to_vec();
        padded.extend_from_slice(&0xbf9f_0000u32.to_le_bytes());
        let code = phoenix_v33b_graphics_code(&padded, false).unwrap();
        assert_eq!(code, bytes, "{name} executable extent");
        assert!(phoenix_v27_pointer_extents(code).unwrap().is_empty());
        let decoded = xenora_decoder::decode(Architecture::Gfx1030, code).unwrap();
        assert_eq!(decoded.len(), offsets.len(), "{name}");
        for (node, &expected) in decoded.iter().zip(offsets) {
            println!("{name} {:04x} {:?}", node.offset, node.instruction);
            assert_eq!(node.offset, expected, "{name}");
        }
    }
}
