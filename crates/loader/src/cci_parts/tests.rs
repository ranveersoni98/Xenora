#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &[u8] = &[0x00, 0x00, 0x81, 0xbf];

    #[test]
    fn public_dxil_shader_kind_ids_do_not_alias_authored_stage_ids() {
        // Microsoft's public DXIL ShaderKind enumeration, not XR2S/FSSM.
        assert_eq!(ShaderStage::Mesh.dxil_kind(), 13);
        assert_eq!(ShaderStage::Amplification.dxil_kind(), 14);
        assert_eq!(ShaderStage::from_dxil_kind(13), Some(ShaderStage::Mesh));
        assert_eq!(ShaderStage::from_dxil_kind(14), Some(ShaderStage::Amplification));
        for kind in 6..=12 {
            assert_eq!(ShaderStage::from_dxil_kind(kind), None);
        }
        assert_eq!(ShaderStage::Mesh.code(), 6);
        assert_eq!(ShaderStage::Amplification.code(), 7);
    }

    #[test]
    fn authored_xdat_builder_aligns_odd_records_without_changing_sizes() {
        let mut xdat = build_xdat(&[(*b"ODD1", vec![1, 2, 3]), (*b"ODD2", vec![4])]);
        assert_eq!(xdat.len(), 40);
        assert_eq!(word(&xdat, 12).unwrap(), 32);
        assert_eq!(word(&xdat, 16).unwrap(), 3);
        assert_eq!(word(&xdat, 24).unwrap(), 36);
        assert_eq!(word(&xdat, 28).unwrap(), 1);
        assert_eq!(&xdat[32..40], &[1, 2, 3, 0, 4, 0, 0, 0]);
        let directory = XdatDirectory::parse(&xdat).unwrap();
        assert_eq!(directory.entry(b"ODD1").unwrap().payload, &[1, 2, 3]);
        assert_eq!(directory.entry(b"ODD2").unwrap().payload, &[4]);
        // Exercise a caller-provided directory lacking final padding.
        xdat.truncate(37);
        let dxil = build_dxil_part(ShaderStage::Vertex, 0x66, &xdat);
        assert_eq!(dxil.len(), 68);
        assert_eq!(word(&dxil, 4).unwrap(), 17);
        assert_eq!(word(&dxil, 16).unwrap(), 56);
        assert!(matches!(DxilEnvelope::parse(&dxil).unwrap().program, DxilProgram::Xdat(_)));
    }


    fn shader(stage: ShaderStage) -> Vec<u8> {
        build_console_shader(stage, 0x66, CODE, 2, 0b11)
    }

    #[test]
    fn ingests_authored_container_and_extracts_every_record() {
        let bytes = shader(ShaderStage::Vertex);
        let shader = ConsoleShader::parse(&bytes, ShaderStage::Vertex).unwrap();
        assert_eq!(shader.stage, ShaderStage::Vertex);
        assert_eq!(shader.shader_model, 0x66);
        assert_eq!(shader.shader_model_major(), 6);
        assert_eq!(shader.shader_model_minor(), 6);
        assert_eq!(shader.dxil_version, 0x106);
        let metadata = shader.metadata.unwrap();
        assert_eq!(metadata.architecture, 0x1030);
        assert_eq!(metadata.user_sgpr_count, 2);
        assert!(metadata.vertex_id && metadata.instance_id);
        assert_eq!(shader.code(ShaderStage::Vertex), Some(CODE));
        assert_eq!(
            shader.entry_tags,
            vec![NATIVE_ENTRY_MAGIC, FSSM_MAGIC]
        );
    }

    #[test]
    fn rejects_a_container_with_the_wrong_stage() {
        let bytes = shader(ShaderStage::Vertex);
        assert_eq!(
            ConsoleShader::parse(&bytes, ShaderStage::Pixel).unwrap_err(),
            CciError::StageMismatch {
                expected: ShaderStage::Pixel,
                actual: ShaderStage::Vertex,
            }
        );
    }

    #[test]
    fn rejects_truncated_dxbc_directory() {
        let mut bytes = shader(ShaderStage::Vertex);
        bytes[28..32].copy_from_slice(&200u32.to_le_bytes());
        assert!(matches!(
            DxbcContainer::parse(&bytes),
            Err(CciError::BadDirectory("DXBC part"))
        ));
        let mut bytes = shader(ShaderStage::Vertex);
        bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(
            DxbcContainer::parse(&bytes),
            Err(CciError::Truncated("DXBC total size"))
        ));
    }

    #[test]
    fn rejects_overlapping_xdat_entries() {
        let mut xdat = build_xdat(&[
            (NATIVE_ENTRY_MAGIC, vec![0u8; 16]),
            (FSSM_MAGIC, vec![0u8; 16]),
        ]);
        // Make the second entry start inside the first.
        let first = u32::from_le_bytes(xdat[12..16].try_into().unwrap());
        xdat[24..28].copy_from_slice(&first.to_le_bytes());
        assert!(matches!(
            XdatDirectory::parse(&xdat),
            Err(CciError::Overlap("XDAT entry"))
        ));
    }

    #[test]
    fn rejects_unknown_compression_and_bad_sizes() {
        let mut record = build_xbch(CODE);
        record[6..8].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            XbchRecord::parse(&record).unwrap_err(),
            CciError::UnknownCompression(0)
        );
        let mut record = build_xbch(CODE);
        record[12..16].copy_from_slice(&8u32.to_le_bytes());
        assert!(matches!(
            XbchRecord::parse(&record),
            Err(CciError::Truncated("XBCH stored size"))
        ));
    }

    #[test]
    fn rejects_bitcode_without_the_llvm_magic() {
        let body = vec![0u8; 32];
        let mut part = vec![0u8; 24];
        part[0..4].copy_from_slice(&0x0001_0066u32.to_le_bytes());
        part[8..12].copy_from_slice(&DXIL_MAGIC);
        part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
        part[16..20].copy_from_slice(&16u32.to_le_bytes());
        part[20..24].copy_from_slice(&4u32.to_le_bytes());
        part.extend_from_slice(&body);
        let words = (part.len() / 4) as u32;
        part[4..8].copy_from_slice(&words.to_le_bytes());
        assert_eq!(
            DxilEnvelope::parse(&part).unwrap_err(),
            CciError::BadMagic("LLVM bitcode")
        );
    }

    #[test]
    fn accepts_a_standard_bitcode_envelope() {
        let mut part = vec![0u8; 24];
        part[0..4].copy_from_slice(&0x0000_0066u32.to_le_bytes());
        part[4..8].copy_from_slice(&8u32.to_le_bytes());
        part[8..12].copy_from_slice(&DXIL_MAGIC);
        part[12..16].copy_from_slice(&0x106u32.to_le_bytes());
        part[16..20].copy_from_slice(&16u32.to_le_bytes());
        part[20..24].copy_from_slice(&8u32.to_le_bytes());
        part.extend_from_slice(&[0u8; 8]);
        part[24..28].copy_from_slice(b"BC\xc0\xde");
        let envelope = DxilEnvelope::parse(&part).unwrap();
        assert_eq!(envelope.stage, ShaderStage::Pixel);
        assert!(matches!(envelope.program, DxilProgram::Bitcode(_)));
    }

    #[test]
    fn rejects_malformed_fssm_and_xr2s() {
        let mut fssm = build_fssm(ShaderStage::Vertex, 1, 0);
        fssm[24..28].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            FssmMetadata::parse(&fssm).unwrap_err(),
            CciError::Unsupported("FSSM reserved field")
        );
        let mut program = build_xr2s(ShaderStage::Vertex, CODE);
        program[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            parse_xr2s(&program, ShaderStage::Vertex).unwrap_err(),
            CciError::StageMismatch {
                expected: ShaderStage::Vertex,
                actual: ShaderStage::Pixel,
            }
        );
        let program = build_xr2s(ShaderStage::Vertex, CODE);
        assert!(matches!(
            parse_xr2s(&program, ShaderStage::Vertex),
            Ok(native) if native.code == CODE
        ));
    }

    #[test]
    fn authored_xdat_requires_a_trailing_four_byte_placeholder() {
        let xdat = build_xdat(&[(FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0))]);
        let mut part = build_dxil_part(ShaderStage::Vertex, 6, &xdat);
        part[20..24].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(
            DxilEnvelope::parse(&part).unwrap_err(),
            CciError::Truncated("DXIL bitcode region")
        );

        let mut part = build_dxil_part(ShaderStage::Vertex, 6, &xdat);
        part[16..20].copy_from_slice(&16u32.to_le_bytes());
        assert_eq!(
            DxilEnvelope::parse(&part).unwrap_err(),
            CciError::Unsupported("authored XDAT requires a trailing four-byte placeholder")
        );
    }

    #[test]
    fn rejects_duplicate_authored_executable_entries() {
        let program = build_xbch(&build_xr2s(ShaderStage::Vertex, CODE));
        let xdat = build_xdat(&[
            (NATIVE_ENTRY_MAGIC, program.clone()),
            (NATIVE_ENTRY_MAGIC, program),
        ]);
        let bytes = ContainerBuilder::new()
            .part(DXIL_MAGIC, build_dxil_part(ShaderStage::Vertex, 6, &xdat))
            .build();
        assert_eq!(
            ConsoleShader::parse(&bytes, ShaderStage::Vertex).unwrap_err(),
            CciError::BadDirectory("duplicate NATV entry")
        );
    }

    #[test]
    fn xdat_rejections_name_the_condition_that_fired() {
        // One entry: the directory ends at 8 + 12 = 20 and the payload
        // starts there.
        let xdat = build_xdat(&[(FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0))]);
        assert!(XdatDirectory::parse(&xdat).is_ok());

        // An offset of 12 points back inside the directory.
        let mut inside = xdat.clone();
        inside[12..16].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(
            XdatDirectory::parse(&inside),
            Err(CciError::InsideDirectory("XDAT entry offset"))
        );

        // An offset of 21 is past the directory but not four-byte aligned.
        let mut misaligned = xdat;
        misaligned[12..16].copy_from_slice(&21u32.to_le_bytes());
        assert_eq!(
            XdatDirectory::parse(&misaligned),
            Err(CciError::Misaligned("XDAT entry offset"))
        );
    }

    #[test]
    fn authored_layout_faults_are_labelled_as_authored() {
        let mut xdat = build_xdat(&[(FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0))]);
        xdat[12..16].copy_from_slice(&12u32.to_le_bytes());
        let bytes = ContainerBuilder::new()
            .part(DXIL_MAGIC, build_dxil_part(ShaderStage::Vertex, 6, &xdat))
            .build();
        assert_eq!(
            ConsoleShader::parse(&bytes, ShaderStage::Vertex).unwrap_err(),
            CciError::AuthoredXdat(Box::new(CciError::InsideDirectory(
                "XDAT entry offset"
            )))
        );
        // The text names the authored interpretation instead of blaming the
        // container for a layout the public headers do not define.
        let text = ConsoleShader::parse(&bytes, ShaderStage::Vertex)
            .unwrap_err()
            .to_string();
        assert!(text.contains("authored XDAT directory layout"), "{text}");
    }

    #[test]
    fn structure_lines_report_structure_only() {
        let lines = structure_lines(&shader(ShaderStage::Vertex)).join("\n");
        assert!(lines.contains("'SFI0'(8)"), "{lines}");
        assert!(lines.contains("'ISG1'(8)"), "{lines}");
        assert!(lines.contains("kind=vertex model=6.6"), "{lines}");
        assert!(lines.contains("bitcode_offset_bytes="), "{lines}");
        assert!(!lines.contains("bitcode_offset_dwords="), "{lines}");
        assert!(lines.contains("body_tag='XDAT'"), "{lines}");
        assert!(lines.contains("xdat header_words:"), "{lines}");
        assert!(
            lines.contains("xdat authored-layout reading (evidence class U): count=2"),
            "{lines}"
        );
        assert!(lines.contains("entry[0] tag='NATV'"), "{lines}");
        assert!(lines.contains("entry[1] tag='FSSM'"), "{lines}");

        // A tag that is not printable ASCII is never rendered as text, and
        // the program bytes are never part of the description.
        let secret = [0x5a, 0xa5, 0x0f, 0xf0, 0x11, 0x22, 0x33, 0x44];
        let bytes = ContainerBuilder::new()
            .part([0xff, 0xc0, 0xde, 0x00], secret.to_vec())
            .build();
        let lines = structure_lines(&bytes).join("\n");
        assert!(lines.contains("non-ascii(8)"), "{lines}");
        assert!(!lines.contains(&format!("{:02x}", secret[0])), "{lines}");

        // A blob that is not a DXBC container is reported as such.
        let lines = structure_lines(&[0u8; 40]).join("\n");
        assert!(lines.contains("dxbc: rejected: DXBC magic is missing"), "{lines}");
    }

    #[test]
    fn zlib_xbch_record_decompresses_and_validates_errors() {
        let xr2s = build_xr2s(ShaderStage::Vertex, CODE);
        let compressed = crate::zlib::compress_zlib_stored(&xr2s);
        let mut xbch = vec![0u8; XBCH_HEADER_BYTES + compressed.len()];
        xbch[..4].copy_from_slice(&XBCH_MAGIC);
        xbch[4..6].copy_from_slice(&1u16.to_le_bytes());
        xbch[6..8].copy_from_slice(&XBCH_FLAG_ZLIB.to_le_bytes());
        xbch[8..12].copy_from_slice(&(xr2s.len() as u32).to_le_bytes());
        xbch[12..16].copy_from_slice(&(compressed.len() as u32).to_le_bytes());
        xbch[XBCH_HEADER_BYTES..].copy_from_slice(&compressed);

        let mut xdat = build_xdat(&[
            (FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0)),
            (NATIVE_ENTRY_MAGIC, xbch.clone()),
        ]);
        while !xdat.len().is_multiple_of(4) {
            xdat.push(0);
        }
        let container = ContainerBuilder::new()
            .part(*b"DXIL", build_dxil_part(ShaderStage::Vertex, 0x66, &xdat))
            .build();
        let parsed = ConsoleShader::parse(&container, ShaderStage::Vertex).unwrap();
        assert_eq!(parsed.code(ShaderStage::Vertex), Some(CODE));

        // The compressed record can precede metadata even when its encoded
        // length is not dword-aligned. Padding belongs to the directory builder.
        let reversed = build_xdat(&[
            (NATIVE_ENTRY_MAGIC, xbch.clone()),
            (FSSM_MAGIC, build_fssm(ShaderStage::Vertex, 0, 0)),
        ]);
        let container = ContainerBuilder::new()
            .part(*b"DXIL", build_dxil_part(ShaderStage::Vertex, 0x66, &reversed))
            .build();
        let parsed = ConsoleShader::parse(&container, ShaderStage::Vertex).unwrap();
        assert_eq!(parsed.code(ShaderStage::Vertex), Some(CODE));

        // Corrupt Adler-32 checksum -> rejected.
        let mut bad_crc = xbch.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xff;
        assert!(matches!(
            XbchRecord::parse(&bad_crc),
            Err(CciError::Unsupported(_))
        ));

        // Truncated zlib stream -> rejected.
        let mut truncated = xbch[..xbch.len() - 3].to_vec();
        truncated[12..16].copy_from_slice(&((compressed.len() - 3) as u32).to_le_bytes());
        assert!(matches!(
            XbchRecord::parse(&truncated),
            Err(CciError::Truncated(_))
        ));

        // Declared raw_size mismatch -> rejected.
        let mut bad_raw = xbch;
        bad_raw[8..12].copy_from_slice(&((xr2s.len() + 4) as u32).to_le_bytes());
        assert!(matches!(
            XbchRecord::parse(&bad_raw),
            Err(CciError::Unsupported(_))
        ));
    }
}


#[cfg(test)]
#[test]
fn phoenix_stream_batch_prefixed_bitcode() {
    // Authored, opaque prefix and a correctly located LLVM magic. This checks
    // the public envelope only; it does not claim LLVM or native GPU execution.
    let mut bytes = vec![0u8; 44];
    bytes[0..4].copy_from_slice(&0x66u32.to_le_bytes());
    bytes[4..8].copy_from_slice(&11u32.to_le_bytes());
    bytes[8..12].copy_from_slice(b"DXIL");
    bytes[16..20].copy_from_slice(&28u32.to_le_bytes());
    bytes[20..24].copy_from_slice(&8u32.to_le_bytes());
    bytes[24..28].copy_from_slice(b"XDAT");
    bytes[36..40].copy_from_slice(b"BC\xc0\xde");
    let envelope = DxilEnvelope::parse(&bytes).unwrap();
    assert!(matches!(envelope.program, DxilProgram::Bitcode(data) if data.len()==8));
    bytes[36] = 0;
    assert!(DxilEnvelope::parse(&bytes).is_err());
}
