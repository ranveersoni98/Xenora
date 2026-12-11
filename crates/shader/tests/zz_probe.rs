// Temporary probe: dump captured guest shader instructions.
use xenora_decoder::Architecture;

#[test]
fn zz_probe_dump() {
    for name in [
        "../../artifacts/phoenix-shaders.GIwQub/phoenix-84552-000-vertex-XDAT.rdna",
        "../../artifacts/phoenix-shaders.GIwQub/phoenix-84552-001-pixel-XDAT.rdna",
    ] {
        let mut bytes = std::fs::read(name).unwrap();
        while bytes.ends_with(&0xbf9f0000u32.to_le_bytes()) {
            bytes.truncate(bytes.len() - 4);
        }
        println!("trimmed {} bytes", bytes.len());
        println!("==== {name} {} bytes", bytes.len());
        println!(
            "v33b = {:?}",
            xenora_shader::phoenix_v33b_graphics_code(&bytes, false).map(|c| c.len())
        );
        println!(
            "extents = {:?}",
            xenora_shader::phoenix_v27_pointer_extents(&bytes)
        );
        match xenora_decoder::decode(Architecture::Gfx1030, &bytes) {
            Ok(list) => {
                for d in &list {
                    println!("{:04x} {:?}", d.offset, d.instruction);
                }
            }
            Err(e) => println!("decode error {e:?}"),
        }
    }
}
