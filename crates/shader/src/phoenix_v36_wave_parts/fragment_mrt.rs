// SPDX-License-Identifier: GPL-3.0-or-later

/// Per invocation, one four-word float vector per enabled target in ascending
/// attachment order. The mask retains logical target indices across gaps.
#[derive(Debug)]
pub struct FragmentMrtProgram {
    pub msl: String,
    pub color_targets: u8,
    pub output_words: usize,
}

fn color_slot(mask: u8, index: u8) -> Result<usize, String> {
    if index >= 8 || mask & (1 << index) == 0 {
        return Err("fragment color target absent or out of range".into());
    }
    Ok((mask & ((1 << index) - 1)).count_ones() as usize)
}

impl FragmentMrtProgram {
    pub fn read_target(&self, words: &[u32], index: u8) -> Result<Vec<[f32; 4]>, String> {
        let offset = 4 * color_slot(self.color_targets, index)?;
        let stride = 4 * self.color_targets.count_ones() as usize;
        if words.len() != self.output_words || !words.len().is_multiple_of(stride) {
            return Err("fragment MRT readback extent mismatch".into());
        }
        words
            .chunks_exact(stride)
            .map(|lane| {
                let rgba = std::array::from_fn(|i| f32::from_bits(lane[offset + i]));
                if rgba.iter().any(|v| !v.is_finite()) {
                    return Err("fragment wave fault or nonfinite color".into());
                }
                Ok(rgba)
            })
            .collect()
    }
}

pub fn compile_fragment_mrt_runtime(
    code: &[u8],
    abi: &FragmentWaveAbi,
) -> Result<FragmentMrtProgram, String> {
    if code.is_empty() || code.len() > MAX_CODE || !code.len().is_multiple_of(4) {
        return Err("invalid fragment code extent".into());
    }
    let nodes = xenora_decoder::decode(Architecture::Gfx1030, code)
        .map_err(|e| format!("native decode: {e:?}"))?;
    compile_fragment_mrt_runtime_decoded(&nodes, abi)
}

pub fn compile_fragment_mrt_runtime_decoded(
    nodes: &[DecodedInstruction],
    abi: &FragmentWaveAbi,
) -> Result<FragmentMrtProgram, String> {
    abi.validate()?;
    let mut color_targets = 0u8;
    let mut done_seen = false;
    for node in nodes {
        let (index, done) = match node.instruction {
            Instruction::NativeCompressedExport {
                target,
                done,
                valid_mask: true,
                ..
            } => (target, done),
            Instruction::Export {
                target: ExportTarget::RenderTarget { index, done },
                ..
            } => (index, done),
            Instruction::NativeCompressedExport { .. } => {
                return Err("compressed fragment export requires VM".into());
            }
            _ => continue,
        };
        if done_seen || index >= 8 || color_targets & (1 << index) != 0 {
            return Err("invalid, duplicate or post-DONE fragment export".into());
        }
        color_targets |= 1 << index;
        done_seen = done;
    }
    if !done_seen {
        return Err("fragment requires a final DONE color export".into());
    }
    let msl = compile_decoded_impl(
        nodes,
        &abi.runtime.base,
        Some(&abi.runtime),
        Some((abi, color_targets)),
    )?;
    // Abi::validate bounds invocations to 65536 and the mask has eight bits.
    let output_words =
        abi.runtime.base.invocations as usize * color_targets.count_ones() as usize * 4;
    Ok(FragmentMrtProgram {
        msl,
        color_targets,
        output_words,
    })
}

// Check actual lane execution as well as the static list. Branches and EXEC
// changes can skip an export, revisit a target or execute DONE out of order.
fn begin_color_export(
    out: &mut String,
    fragment: Option<(&FragmentWaveAbi, u8)>,
    index: u8,
    done: bool,
) -> Result<usize, String> {
    let (_, mask) = fragment.ok_or("fragment ABI missing")?;
    let slot = color_slot(mask, index)?;
    let bit = 1u32 << index;
    writeln!(out,"if(active) {{ if(exported || (written_colors&{bit}u)!=0u) fault=true; written_colors|={bit}u;").unwrap();
    if done {
        out.push_str("exported=true;\n");
    }
    Ok(slot)
}

#[test]
fn fragment_mrt_sparse_readback_and_export_order() {
    let abi = FragmentWaveAbi {
        runtime: RuntimeWaveAbi {
            base: Abi::position(64, 0),
            vgprs: vec![0],
            raw_buffers: vec![],
        },
        interpolants: vec![],
    };
    let code = |first: u32, last: u32| {
        [first, 0, last, 0, 0xbf810000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let bytes = code(0xf800147f, 0xf800184f);
    let program = compile_fragment_mrt_runtime(&bytes, &abi).unwrap();
    assert_eq!(program.color_targets, 0x90);
    assert_eq!(program.output_words, 512);
    assert!(program.msl.contains("colors[1]=as_type<uint4>"));
    assert!(program.msl.contains("colors[0][0]="));
    assert!(program.msl.contains("written_colors!=144u"));
    assert!(compile_fragment_runtime(&bytes, &abi).is_err());
    let mut words = vec![0u32; 512];
    words[8] = 1f32.to_bits();
    words[15] = 2f32.to_bits();
    assert_eq!(program.read_target(&words, 4).unwrap()[1], [1., 0., 0., 0.]);
    assert_eq!(program.read_target(&words, 7).unwrap()[1], [0., 0., 0., 2.]);
    assert!(program.read_target(&words, 5).is_err());
    assert!(program.read_target(&words[..511], 4).is_err());
    words[0] = f32::NAN.to_bits();
    assert!(program.read_target(&words, 4).is_err());
    for (first, last) in [
        (0xf8001c7f, 0xf800184f),
        (0xf800147f, 0xf800187f),
        (0xf800147f, 0xf800104f),
    ] {
        assert!(compile_fragment_mrt_runtime(&code(first, last), &abi).is_err());
    }
}
