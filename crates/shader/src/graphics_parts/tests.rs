#[cfg(test)]
mod tests {
    use super::*;
    use xenora_decoder::VectorAluOp;

    fn lift(
        stage: Stage,
        decoded: &[DecodedInstruction],
        length: usize,
    ) -> Result<StageIr, CompileError> {
        super::lift(stage, decoded, length, &GraphicsAbi::synthetic(), true)
    }


    #[test]
    fn phoenix_v41_packed_export_lifts_and_rejects() {
        let make = |target, done, valid_mask| [
            instruction(0, Instruction::MoveB32 {dst:8, src:VectorSource::Immediate(0x34003800)}),
            instruction(8, Instruction::MoveB32 {dst:9, src:VectorSource::Immediate(0x3c003a00)}),
            instruction(16, Instruction::NativeCompressedExport {target, sources:[8,9], done, valid_mask}),
            instruction(24, Instruction::EndProgram),
        ];
        let program = make(0,true,true);
        let p = lift(Stage::Pixel,&program,28).unwrap();
        assert!(p.colors[0].as_ref().unwrap().done);
        assert!(matches!(p.values[2].1, Op::ExportHalf(Value(0),false)));
        assert!(matches!(p.values[3].1, Op::ExportHalf(Value(0),true)));
        assert!(matches!(p.values[4].1, Op::ExportHalf(Value(1),false)));
        assert!(matches!(p.values[5].1, Op::ExportHalf(Value(1),true)));
        let mut ir=String::new(); let mut msl=String::new();
        emit_values(&p,&mut ir,&mut msl);
        assert!(msl.contains(">> 16u"));
        assert!(msl.contains("as_type<half>(ushort("));
        assert!(lift(Stage::Pixel,&make(8,true,true),28).is_err());
        assert!(lift(Stage::Pixel,&make(0,true,false),28).is_err());
        assert!(lift(Stage::Vertex,&program,28).is_err());
        let mut duplicate=program.to_vec();
        duplicate.insert(3,instruction(24,Instruction::NativeCompressedExport{target:0,sources:[8,9],done:true,valid_mask:true}));
        duplicate[4].offset=32;
        assert!(lift(Stage::Pixel,&duplicate,36).is_err());
    }

    const SAMPLE_OFFSET: usize = 8;

    fn pixel_sample(dst: u8, coord: u8, resource: u8) -> Result<StageIr, CompileError> {
        let init = |offset, dst, value: f32| DecodedInstruction {
            offset,
            byte_len: 4,
            instruction: Instruction::MoveB32 {
                dst,
                src: VectorSource::Immediate(value.to_bits()),
            },
        };
        let instructions = [
            init(0, 254, 0.25),
            init(4, 255, 0.75),
            DecodedInstruction {
                offset: SAMPLE_OFFSET,
                byte_len: 8,
                instruction: Instruction::ImageSampleLz {
                    dst,
                    coord,
                    resource,
                    sampler: 8,
                    dmask: 0xf,
                },
            },
            DecodedInstruction {
                offset: 16,
                byte_len: 8,
                instruction: Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [252, 253, 254, 255],
                },
            },
            DecodedInstruction {
                offset: 24,
                byte_len: 4,
                instruction: Instruction::EndProgram,
            },
        ];
        lift(Stage::Pixel, &instructions, 28)
    }

    fn instruction(offset: usize, instruction: Instruction) -> DecodedInstruction {
        DecodedInstruction {
            offset,
            byte_len: 4,
            instruction,
        }
    }

    fn half_pixel_program(select: PackedSelect, low_neg: u8) -> Vec<DecodedInstruction> {
        vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3c00_3c00),
                },
            ),
            instruction(
                4,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::ConvertF16ToF32,
                    dst: 9,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                8,
                Instruction::VectorPackedFloatVop3 {
                    op: VectorPackedOp::AddF16,
                    dst: 10,
                    src0: 9,
                    src1: 9,
                    low_neg,
                    high_neg: 0,
                    select,
                },
            ),
            instruction(
                12,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [10, 10, 10, 10],
                },
            ),
            instruction(16, Instruction::EndProgram),
        ]
    }

    #[test]
    fn accepts_half_conversions_and_packed_arithmetic() {
        let ir = lift(
            Stage::Pixel,
            &half_pixel_program(PackedSelect::DEFAULT, 0),
            20,
        )
        .unwrap();
        assert!(matches!(
            ir.values[1].1,
            Op::Unary(VectorUnary::ConvertF16ToF32, Value(0))
        ));
        assert!(matches!(
            ir.values[2].1,
            Op::PackedF16 {
                op: VectorPackedOp::AddF16,
                first: Value(1),
                second: Value(1),
                third: None,
                ..
            }
        ));
    }

    #[test]
    fn accepts_non_default_half_fields() {
        for (select, low_neg) in [
            (
                PackedSelect {
                    low: 1,
                    ..PackedSelect::DEFAULT
                },
                0,
            ),
            (
                PackedSelect {
                    high: 0b011,
                    ..PackedSelect::DEFAULT
                },
                0,
            ),
            (
                PackedSelect {
                    clamp: true,
                    ..PackedSelect::DEFAULT
                },
                0,
            ),
            (PackedSelect::DEFAULT, 1),
        ] {
            let ir = lift(Stage::Pixel, &half_pixel_program(select, low_neg), 20)
                .expect("non-default packed fields are accepted");
            assert!(matches!(
                ir.values[2].1,
                Op::PackedF16 {
                    select: actual,
                    low_neg: actual_neg,
                    ..
                } if actual == select && actual_neg == low_neg
            ));
        }
    }


    #[test]
    fn phoenix_v32_graphics_unary_immediate(){
        let instructions=vec![instruction(0,Instruction::VectorUnary{op:VectorUnaryOp::NotB32,dst:8,src:VectorSource::Immediate(0x12345678)}),instruction(4,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8,8,8,8]}),instruction(8,Instruction::EndProgram)];
        let ir=lift(Stage::Pixel,&instructions,12).unwrap();assert!(matches!(ir.values[0].1,Op::Constant(0x12345678)));assert!(matches!(ir.values[1].1,Op::Unary(VectorUnary::Not,Value(0))));
    }

    #[test]
    fn phoenix_v77_loop_lowers_to_do_while() {
        use xenora_decoder::VectorAluOp;
        // v8 += v10; v9 += 1.0; while (v9 < v10) repeat. (Vertex stage:
        // binary32 VectorAlu arithmetic is vertex-only in this lifter.)
        let instructions = vec![
            instruction(0, Instruction::MoveB32 { dst: 8, src: VectorSource::Immediate(0) }),
            instruction(4, Instruction::MoveB32 { dst: 9, src: VectorSource::Immediate(0) }),
            instruction(8, Instruction::MoveB32 { dst: 10, src: VectorSource::Immediate(0x4040_0000) }),
            instruction(12, Instruction::MoveB32 { dst: 11, src: VectorSource::Immediate(0x3f80_0000) }),
            instruction(16, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 8, src0: VectorSource::Register(8), src1: 10 }),
            instruction(20, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 9, src0: VectorSource::Register(9), src1: 11 }),
            instruction(24, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(9), src1: 10 }),
            instruction(28, Instruction::BranchVccNonzero { target: 16 }),
            instruction(32, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Vertex, &instructions, 36).expect("accumulator loop lifts");
        assert!(ir.values.iter().any(|(_, v)| matches!(v, Op::LoopBegin)));
        assert!(ir.values.iter().any(|(_, v)| matches!(v, Op::LoopBackedge { continue_when_nonzero: true, .. })));
        let mut text = String::new();
        let mut msl = String::new();
        emit_values(&ir, &mut text, &mut msl);
        assert!(msl.contains("do {"), "{msl}");
        assert!(msl.contains("while (false)"), "{msl}");
        assert!(msl.contains("break;"), "{msl}");
        assert!(text.contains("loop.phi"), "{text}");

        // A backward branch whose body writes a register with no initial
        // value is an honest refusal, not a silent zero.
        let uninit = vec![
            instruction(0, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 8, src0: VectorSource::Register(8), src1: 8 }),
            instruction(4, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(8), src1: 8 }),
            instruction(8, Instruction::BranchVccNonzero { target: 0 }),
            instruction(12, Instruction::EndProgram),
        ];
        assert!(lift(Stage::Vertex, &uninit, 16).is_err());

        // Nested loops: inner counter resets each outer iteration; both
        // backedges close their own do-while.
        let nested = vec![
            instruction(0, Instruction::MoveB32 { dst: 8, src: VectorSource::Immediate(0) }),
            instruction(4, Instruction::MoveB32 { dst: 9, src: VectorSource::Immediate(0) }),
            instruction(8, Instruction::MoveB32 { dst: 10, src: VectorSource::Immediate(0x4000_0000) }),
            instruction(12, Instruction::MoveB32 { dst: 11, src: VectorSource::Immediate(0x3f80_0000) }),
            instruction(16, Instruction::MoveB32 { dst: 12, src: VectorSource::Immediate(0) }),
            instruction(20, Instruction::MoveB32 { dst: 13, src: VectorSource::Immediate(0x4000_0000) }),
            // outer header 24: v9 += 1.0; v12 = 0
            instruction(24, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 9, src0: VectorSource::Register(9), src1: 11 }),
            instruction(28, Instruction::MoveB32 { dst: 12, src: VectorSource::Immediate(0) }),
            // inner header 32: v8 += v10; v12 += 1.0; while v12 < v10
            instruction(32, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 8, src0: VectorSource::Register(8), src1: 10 }),
            instruction(36, Instruction::VectorAlu { op: VectorAluOp::AddF32, dst: 12, src0: VectorSource::Register(12), src1: 11 }),
            instruction(40, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(12), src1: 10 }),
            instruction(44, Instruction::BranchVccNonzero { target: 32 }),
            // while v9 < v13 repeat outer
            instruction(48, Instruction::VectorCompare { op: xenora_decoder::VectorCompareOp::CmpLtF32, src0: VectorSource::Register(9), src1: 13 }),
            instruction(52, Instruction::BranchVccNonzero { target: 24 }),
            instruction(56, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Vertex, &nested, 60).expect("nested loops lift");
        let mut text = String::new();
        let mut msl = String::new();
        emit_values(&ir, &mut text, &mut msl);
        assert_eq!(msl.matches("do {").count(), 2, "{msl}");
        assert_eq!(msl.matches("while (false)").count(), 2, "{msl}");
    }

    #[test]
    fn phoenix_v31_graphics_integer_ternary() {
        use xenora_decoder::VectorIntegerTernaryVop3Op as T;
        let instructions=vec![
            instruction(0,Instruction::MoveB32{dst:8,src:VectorSource::Immediate(0x12345678)}),
            instruction(4,Instruction::VectorIntegerMixedVop3{op:T::BfeU32,dst:9,src0:VectorSource::Register(8),src1:VectorSource::Immediate(4),src2:VectorSource::Immediate(8)}),
            instruction(12,Instruction::VectorIntegerTernaryVop3{op:T::Med3U32,dst:10,src0:8,src1:9,src2:9}),
            instruction(20,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[10,10,10,10]}),
            instruction(24,Instruction::EndProgram),
        ];
        let ir=lift(Stage::Pixel,&instructions,28).expect("integer ternary stage");
        assert!(ir.values.iter().any(|(_,v)|matches!(v,Op::IntegerTernary(super::super::VectorTernary::BfeU32,..))));
        assert!(ir.values.iter().any(|(_,v)|matches!(v,Op::IntegerTernary(super::super::VectorTernary::Med3U32,..))));
        let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
        assert!(text.contains("BfeU32"));assert!(text.contains("Med3U32"));assert!(msl.contains("as_type<float>"));
    }

    #[test]
    fn accepts_bitwise_unary_and_integer_binary_operations() {
        let instructions = vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3f00_0000),
                },
            ),
            instruction(
                4,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::NotB32,
                    dst: 9,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                8,
                Instruction::VectorAlu {
                    op: VectorAluOp::XorB32,
                    dst: 10,
                    src0: VectorSource::Register(9),
                    src1: 9,
                },
            ),
            instruction(
                12,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::ConvertF32ToI32,
                    dst: 11,
                    src: VectorSource::Register(10),
                },
            ),
            instruction(
                16,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [11, 11, 11, 11],
                },
            ),
            instruction(20, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Pixel, &instructions, 24).expect("lift integer math");
        assert!(matches!(
            ir.values[1].1,
            Op::Unary(VectorUnary::Not, Value(0))
        ));
        assert!(matches!(
            ir.values[2].1,
            Op::IntegerBinary(VectorBinary::Xor, Value(1), Value(1))
        ));
        assert!(matches!(
            ir.values[3].1,
            Op::Unary(VectorUnary::ConvertF32ToI32, Value(2))
        ));
    }

    fn packed_program(select: PackedSelect) -> Vec<DecodedInstruction> {
        vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3800_3800),
                },
            ),
            instruction(
                4,
                Instruction::MoveB32 {
                    dst: 9,
                    src: VectorSource::Immediate(0x0400_0400),
                },
            ),
            instruction(
                8,
                Instruction::VectorPackedVop3 {
                    op: VectorPackedOp::AddI16,
                    dst: 10,
                    src0: 8,
                    src1: 9,
                    select,
                },
            ),
            instruction(
                12,
                Instruction::VectorPackedDotVop3 {
                    op: VectorPackedOp::Dot2I16,
                    dst: 11,
                    src0: 10,
                    src1: 10,
                    src2: 10,
                },
            ),
            instruction(
                16,
                Instruction::Export {
                    target: ExportTarget::RenderTarget {
                        index: 0,
                        done: true,
                    },
                    sources: [11, 11, 11, 11],
                },
            ),
            instruction(20, Instruction::EndProgram),
        ]
    }

    #[test]
    fn accepts_packed_integer_and_dot_operations() {
        let ir = lift(Stage::Pixel, &packed_program(PackedSelect::DEFAULT), 24).unwrap();
        assert!(matches!(
            ir.values[2].1,
            Op::PackedInteger {
                op: VectorPackedOp::AddI16,
                first: Value(0),
                second: Value(1),
                third: None,
                ..
            }
        ));
        assert!(matches!(
            ir.values[3].1,
            Op::PackedDot(VectorPackedOp::Dot2I16, Value(2), Value(2), Value(2))
        ));
        let selected = PackedSelect {
            low: 1,
            ..PackedSelect::DEFAULT
        };
        let ir = lift(Stage::Pixel, &packed_program(selected), 24)
            .expect("non-default packed integer selection is accepted");
        assert!(matches!(
            ir.values[2].1,
            Op::PackedInteger { select, .. } if select == selected
        ));
    }

    #[test]
    fn helper_blocks_follow_the_emitted_operations() {
        let ir = lift(
            Stage::Pixel,
            &half_pixel_program(PackedSelect::DEFAULT, 0),
            20,
        )
        .unwrap();
        assert!(uses_packed_f16(&ir));
        assert!(uses_half_conversion(&ir));
        assert!(!uses_integer_to_half(&ir));
        assert!(!uses_float_int(&ir));
        assert!(!uses_dots(&ir));
    }

    #[test]
    fn accepts_rounding_fract_and_frexp_forms() {
        let instructions = vec![
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 8,
                    src: VectorSource::Immediate(0x3e99_999a),
                },
            ),
            instruction(
                4,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::ConvertF16ToF32,
                    dst: 9,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                8,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::RoundNearestEvenF16,
                    dst: 10,
                    src: VectorSource::Register(9),
                },
            ),
            instruction(
                12,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::FractF32,
                    dst: 11,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(
                16,
                Instruction::VectorUnary {
                    op: VectorUnaryOp::FrexpMantF32,
                    dst: 12,
                    src: VectorSource::Register(8),
                },
            ),
            instruction(20, Instruction::EndProgram),
        ];
        let ir = lift(Stage::Pixel, &instructions, 24).expect("lift rounding/fract/frexp");
        assert!(uses_half_rounding(&ir));
        assert!(uses_half_conversion(&ir));
        assert!(uses_f32_fract(&ir));
        assert!(!uses_half_fract(&ir));
        assert!(!uses_packed_f16(&ir));
    }

    #[test]
    fn samples_with_upper_register_spans() {
        let ir = pixel_sample(252, 254, 0).unwrap();
        assert_eq!(
            ir.colors[0].as_ref().unwrap().values.map(|value| value.0),
            [3, 4, 5, 6]
        );
        assert!(matches!(
            ir.values[2],
            (
                Some(SAMPLE_OFFSET),
                Op::Sample2d {
                    lod: None,
                    u: Value(0),
                    v: Value(1),
                    texture_index: 0,
                    sampler_index: 0
                }
            )
        ));
        for (component, (offset, op)) in (0..4).zip(&ir.values[3..]) {
            assert_eq!(*offset, Some(SAMPLE_OFFSET));
            assert!(matches!(
                op,
                Op::SampleChannel { sample: Value(2), component: actual }
                    if *actual == component
            ));
        }
    }

    fn abi_with_attributes() -> GraphicsAbi {
        GraphicsAbi {
            indexed_cbvs: Vec::new(), vertex_buffers: vec![VertexBuffer {
                slot: 0,
                stride: 20,
                step_rate: InputRate::PerVertex,
            }],
            vertex_attributes: vec![
                VertexAttribute {
                    vgpr: 0,
                    buffer: 0,
                    offset: 0,
                    format: VertexFormat::Float32x4,
                },
                VertexAttribute {
                    vgpr: 4,
                    buffer: 0,
                    offset: 16,
                    format: VertexFormat::Float32,
                },
            ],
            ..GraphicsAbi::default()
        }
    }


    #[test]
    fn phoenix_v37_2_packed_vertex_attributes() {
        for format in [VertexFormat::Unorm8x4, VertexFormat::Uint8x4,
                       VertexFormat::Snorm8x4, VertexFormat::Sint8x4] {
            assert_eq!(format.byte_width(), 4);
            assert_eq!(format.components(), 4);
            let mut abi = abi_with_attributes();
            abi.vertex_buffers[0].stride = 4;
            abi.vertex_attributes.truncate(1);
            abi.vertex_attributes[0].format = format;
            super::validate_graphics_abi(&abi).expect("packed attribute fits one dword");
            let instructions = [
                instruction(0, Instruction::Export { target: ExportTarget::Position0, sources: [0,1,2,3] }),
                instruction(4, Instruction::EndProgram),
            ];
            let ir = super::lift(Stage::Vertex, &instructions, 8, &abi, false).unwrap();
            let (mut ir_text, mut msl) = (String::new(), String::new());
            super::emit_values(&ir, &mut ir_text, &mut msl);
            for component in 0..4 {
                let expr = format.packed_rgba8_component_msl("vertex_buffer0[vertex_id * 1u + 0u]", component).unwrap();
                assert!(msl.contains(&expr), "missing channel {component}: {msl}");
            }
            assert!(!msl.contains("vertex_buffer0[vertex_id * 1u + 1u]"));
            assert!(format.packed_rgba8_component_msl("word", 4).is_none());
            abi.vertex_attributes[0].offset = 4;
            assert!(super::validate_graphics_abi(&abi).is_err());
        }
        let mut abi = abi_with_attributes();
        abi.vertex_attributes[0].format = VertexFormat::Unorm8x4;
        abi.vertex_attributes[1].offset = 4;
        abi.vertex_buffers[0].stride = 8;
        assert!(super::validate_graphics_abi(&abi).is_ok());
        abi.vertex_attributes[1].vgpr = 3;
        assert!(super::validate_graphics_abi(&abi).is_err());
    }

    #[test]
    fn explicit_vertex_attributes_lower_to_indexed_buffer_loads() {
        let abi = abi_with_attributes();
        let instructions = [
            instruction(
                0,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    sources: [0, 1, 2, 3],
                },
            ),
            instruction(4, Instruction::EndProgram),
        ];
        let ir = super::lift(Stage::Vertex, &instructions, 8, &abi, false)
            .expect("lift explicit vertex attributes");
        assert_eq!(ir.values.len(), 5);
        assert_eq!(
            ir.values[0].1,
            Op::VertexAttribute {
                buffer: 0,
                stride: 20,
                offset: 0,
                format: VertexFormat::Float32x4,
                component: 0,
                step_rate: InputRate::PerVertex,
            }
        );
        assert_eq!(
            ir.values[4].1,
            Op::VertexAttribute {
                buffer: 0,
                stride: 20,
                offset: 16,
                format: VertexFormat::Float32,
                component: 0,
                step_rate: InputRate::PerVertex,
            }
        );
        let (mut ir_text, mut msl) = (String::new(), String::new());
        super::emit_values(&ir, &mut ir_text, &mut msl);
        assert!(msl.contains("vertex_buffer0[vertex_id * 5u + 4u]"), "{msl}");
        assert!(ir_text.contains("load.vertex.Float32x4"), "{ir_text}");
    }

    #[test]
    fn instance_rate_attributes_use_the_instance_id() {
        let mut abi = abi_with_attributes();
        abi.vertex_buffers[0].step_rate = InputRate::PerInstance;
        let instructions = [
            instruction(
                0,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    sources: [0, 1, 2, 3],
                },
            ),
            instruction(4, Instruction::EndProgram),
        ];
        let ir = super::lift(Stage::Vertex, &instructions, 8, &abi, false).unwrap();
        let (mut ir_text, mut msl) = (String::new(), String::new());
        super::emit_values(&ir, &mut ir_text, &mut msl);
        assert!(msl.contains("vertex_buffer0[instance_id * 5u + 0u]"), "{msl}");
    }

    #[test]
    fn initialized_scalar_constant_moves_succeed() {
        let abi = GraphicsAbi {
            indexed_cbvs: Vec::new(), constant_buffers: vec![ConstantBuffer { slot: 3, size: 16 }],
            scalar_constants: vec![ScalarConstant {
                sgpr: 0,
                slot: 3,
                word: 2,
            }],
            ..GraphicsAbi::default()
        };
        let instructions = [
            instruction(
                0,
                Instruction::MoveB32 {
                    dst: 0,
                    src: VectorSource::Scalar(0),
                },
            ),
            instruction(
                4,
                Instruction::Export {
                    target: ExportTarget::Position0,
                    sources: [0, 0, 0, 0],
                },
            ),
            instruction(8, Instruction::EndProgram),
        ];
        let ir = super::lift(Stage::Vertex, &instructions, 12, &abi, false).unwrap();
        assert_eq!(ir.values[0].1, Op::UniformConstant { slot: 3, word: 2 });
    }

    #[test]
    fn scalar_buffer_loads_require_waitcnt_and_stay_in_bounds() {
        let abi = GraphicsAbi {
            indexed_cbvs: Vec::new(), constant_buffers: vec![ConstantBuffer { slot: 2, size: 16 }],
            scalar_buffers: vec![ScalarBuffer {
                sgpr: 8,
                slot: 2,
            }],
            ..GraphicsAbi::default()
        };
        let load = instruction(
            0,
            Instruction::ScalarBufferLoad {
                dst: 0,
                resource: 8,
                offset: 4,
                soffset: None,
                dwords: 1,
            },
        );
        let read = instruction(
            4,
            Instruction::MoveB32 {
                dst: 0,
                src: VectorSource::Scalar(0),
            },
        );
        let wait = instruction(8, Instruction::WaitScalarLoad);
        let export = instruction(
            12,
            Instruction::Export {
                target: ExportTarget::Position0,
                sources: [0, 0, 0, 0],
            },
        );
        let end = instruction(16, Instruction::EndProgram);
        assert!(matches!(
            super::lift(
                Stage::Vertex,
                &[load, read, export, end],
                20,
                &abi,
                false
            ),
            Err(CompileError::Verify { offset: 4, reason })
                if reason == "scalar load result is read before s_waitcnt lgkmcnt(0)"
        ));
        let ir = super::lift(
            Stage::Vertex,
            &[load, wait, read, export, end],
            20,
            &abi,
            false,
        )
        .expect("lift scalar buffer load after waitcnt");
        assert_eq!(ir.values[0].1, Op::BufferLoad { slot: 2, word: 1 });

        let out_of_bounds = instruction(
            0,
            Instruction::ScalarBufferLoad {
                dst: 0,
                resource: 8,
                offset: 16,
                soffset: None,
                dwords: 1,
            },
        );
        assert!(matches!(
            super::lift(
                Stage::Vertex,
                &[out_of_bounds, wait, read, export, end],
                20,
                &abi,
                false
            ),
            Err(CompileError::Verify { reason, .. })
                if reason == "scalar buffer load exceeds the declared constant buffer"
        ));
    }

    #[test]
    fn graphics_abi_validation_rejects_ambiguous_metadata() {
        let valid = abi_with_attributes();
        assert!(validate_graphics_abi(&valid).is_ok());

        let mut overlapping = valid.clone();
        overlapping.vertex_attributes[1].vgpr = 3;
        assert!(matches!(
            validate_graphics_abi(&overlapping),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute VGPR ranges overlap"
        ));

        let mut undeclared = valid.clone();
        undeclared.vertex_attributes[0].buffer = 5;
        assert!(matches!(
            validate_graphics_abi(&undeclared),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute names an undeclared vertex buffer"
        ));

        let mut past_stride = valid.clone();
        past_stride.vertex_attributes[1].offset = 17;
        assert!(matches!(
            validate_graphics_abi(&past_stride),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute offset must be a multiple of four"
        ));
        past_stride.vertex_attributes[1].offset = 16;
        past_stride.vertex_buffers[0].stride = 16;
        assert!(matches!(
            validate_graphics_abi(&past_stride),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "vertex attribute reads past the declared stride"
        ));

        let mut duplicate_slot = valid.clone();
        duplicate_slot.constant_buffers = vec![ConstantBuffer { slot: 0, size: 4 }];
        assert!(matches!(
            validate_graphics_abi(&duplicate_slot),
            Err(CompileError::GraphicsAbi { reason })
                if reason == "graphics ABI binding slots are not unique"
        ));
    }

    #[test]
    fn rejects_invalid_sample_spans_before_reading_operands() {
        for (dst, coord, resource, expected) in [
            (252, 255, 0, "image sample coordinate pair exceeds v255"),
            (253, 254, 0, "image sample result span exceeds v255"),
            (255, 2, 0, "image sample result span exceeds v255"),
            // v200 is neither written nor a seeded pixel input (VGPR0-3
            // are sample/center barycentrics), so the read still rejects.
            (252, 200, 0, "source VGPR is uninitialized or reserved"),
            (
                253,
                255,
                4,
                "sampling outside synthetic resource binding ABI s[0:7] and s[8:11]",
            ),
        ] {
            assert!(
                matches!(
                    pixel_sample(dst, coord, resource),
                    Err(CompileError::Verify { offset: SAMPLE_OFFSET, reason })
                        if reason == expected
                ),
                "expected a failure at the sample instruction for v{dst}, v{coord}, s{resource}"
            );
        }
    }
}

// PHOENIX_FIRST_LIGHT_V27

#[cfg(test)]
#[test]
fn phoenix_v28_scalar_descriptor_overlap(){
    let mut abi=GraphicsAbi::default();abi.constant_buffers=vec![ConstantBuffer{slot:1,size:64},ConstantBuffer{slot:2,size:64}];abi.scalar_buffers=vec![ScalarBuffer{sgpr:4,slot:1},ScalarBuffer{sgpr:6,slot:2}];
    assert!(validate_graphics_abi(&abi).is_err());abi.scalar_buffers[1].sgpr=8;assert!(validate_graphics_abi(&abi).is_ok());
}

// PHOENIX_FIRST_LIGHT_V28


// PHOENIX_V37_4_NATIVE_BINDINGS
// Textures and samplers occupy independent binding namespaces. A shader
// may sample two textures with one sampler, or one texture with two samplers.
// Textures loaded through the DIM5 array form (TexelLoad with a slice, or
// its TFE fail-flag companion) are declared texture2d_array so the
// emitted read(coord, slice) and get_array_size() bounds check are valid
// Metal. A texture also sampled through Sample2d/Sample2dImplicit keeps
// the plain texture2d declaration (mixed use stays unsupported, as
// before) because sampled array reads would need a slice argument the
// sampled ops do not carry.
fn phoenix_v374_sample_parameters_with_array(bindings:&[TextureBinding], array_textures:&std::collections::BTreeSet<u8>)->Vec<String>{
    let textures:std::collections::BTreeSet<_>=bindings.iter().map(|b|b.texture).collect();
    let samplers:std::collections::BTreeSet<_>=bindings.iter().map(|b|b.sampler_index).collect();
    textures.into_iter().map(|texture|{
        if array_textures.contains(&texture) {
            format!("texture2d_array<float, access::sample> tex{texture} [[texture({texture})]]")
        } else {
            format!("texture2d<float, access::sample> tex{texture} [[texture({texture})]]")
        }
    })
        .chain(samplers.into_iter().map(|sampler|format!("sampler samp{sampler} [[sampler({sampler})]]"))).collect()
}
#[cfg(test)]
#[test]
fn phoenix_v37_4_shared_sampler_and_texture_declarations(){
    let bindings=[TextureBinding{resource:0,sampler:16,texture:1,sampler_index:2},TextureBinding{resource:8,sampler:16,texture:6,sampler_index:2},TextureBinding{resource:0,sampler:20,texture:1,sampler_index:3}];
    let p=phoenix_v374_sample_parameters_with_array(&bindings,&std::collections::BTreeSet::new());
    assert_eq!(p.len(),4);
    for tag in ["[[texture(1)]]","[[texture(6)]]","[[sampler(2)]]","[[sampler(3)]]"] {assert_eq!(p.iter().filter(|s|s.contains(tag)).count(),1);}
}


// PHOENIX_V47_SHADER_EXECUTION
#[cfg(test)]
#[test]
fn phoenix_v47_scalar_mov_preserves_literal_and_rejects_pending() {
    use xenora_decoder::{ScalarUnaryOp,ScalarSource};
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:8,src:ScalarSource::Immediate(0x3f800000)}),
        d(4,Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:9,src:ScalarSource::Register(8)}),
        d(8,Instruction::MoveB32{dst:0,src:VectorSource::Scalar(9)}),
        d(12,Instruction::Export{target:ExportTarget::Position0,sources:[0;4]}),
        d(16,Instruction::EndProgram),
    ];
    let abi=GraphicsAbi::default();
    let result=lift(Stage::Vertex,&nodes,20,&abi,false).unwrap();
    assert!(result.values.iter().any(|(_,op)|matches!(op,Op::Constant(0x3f800000))));
    let mut bad=nodes;
    bad[0].instruction=Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:8,src:ScalarSource::Register(10)};
    assert!(lift(Stage::Vertex,&bad,20,&abi,false).is_err());
    bad[0].instruction=Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:126,src:ScalarSource::Immediate(0)};
    assert!(lift(Stage::Vertex,&bad,20,&abi,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v47_packed_color_conversion_uses_bitwise_helper() {
    use xenora_decoder::VectorAluOp;
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        d(4,Instruction::MoveB32{dst:3,src:VectorSource::Immediate(0)}),
        d(8,Instruction::VectorAlu{op:VectorAluOp::CvtPkrtzF16F32,dst:4,src0:VectorSource::Register(2),src1:3}),
        d(12,Instruction::NativeCompressedExport{target:0,sources:[4,4],done:true,valid_mask:true}),
        d(16,Instruction::EndProgram),
    ];
    let result=lift(Stage::Pixel,&nodes,20,&GraphicsAbi::default(),false).unwrap();
    assert!(result.values.iter().any(|(_,op)|matches!(op,Op::IntegerBinary(VectorBinary::CvtPkrtzF16F32,_,_))));
    let mut ir=String::new();let mut msl=String::new();
    emit_values(&result,&mut ir,&mut msl);
    assert!(msl.contains("xenora_pkrtz_f16(as_type<uint>"));
}


// PHOENIX_V49_SIGNATURE_RECOVERY
#[cfg(test)]
#[test]
fn phoenix_v49_fragment_float_arithmetic_explicit_only() {
    use xenora_decoder::VectorAluOp;
    let d=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[
        d(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0.25f32.to_bits())}),
        d(4,Instruction::MoveB32{dst:3,src:VectorSource::Immediate(0.5f32.to_bits())}),
        d(8,Instruction::VectorAlu{op:VectorAluOp::AddF32,dst:4,src0:VectorSource::Register(2),src1:3}),
        d(12,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[4,4,4,4]}),
        d(16,Instruction::EndProgram),
    ];
    let out=lift(Stage::Pixel,&nodes,20,&GraphicsAbi::default(),false).unwrap();
    let mut ir=String::new();let mut msl=String::new();emit_values(&out,&mut ir,&mut msl);
    assert!(out.values.iter().any(|(_,op)|matches!(op,Op::Binary(Binary::Vector(VectorBinary::AddF32),_,_))));
    assert!(msl.contains(" + "));
    assert!(lift(Stage::Pixel,&nodes,20,&GraphicsAbi::synthetic(),true).is_err());
    let mut bad=nodes;bad[2].instruction=Instruction::VectorAlu{op:VectorAluOp::AddF32,dst:1,src0:VectorSource::Register(2),src1:3};
    assert!(lift(Stage::Pixel,&bad,20,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v50_explicit_fma_is_fused(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(4,Instruction::NativeFmaF32{dst:3,sources:[VectorSource::Register(2),VectorSource::Immediate(0x40000000),VectorSource::Immediate(0x40400000)],abs:0,neg:0,omod:0,clamp:false}),
        n(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[3;4]}),n(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains("fma("));assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::F32Fma(..))));
    let mut bad=nodes;bad[1].instruction=Instruction::NativeFmaF32{dst:3,sources:[VectorSource::Scalar(50);3],abs:0,neg:0,omod:0,clamp:false};
    assert!(lift(Stage::Pixel,&bad,16,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v51_mask_raster_proof(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let mut nodes=[n(0,Instruction::NativeMaskPair{dst:14,src:126,wqm:false}),
        n(4,Instruction::NativeMaskPair{dst:126,src:126,wqm:true}),
        n(8,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(12,Instruction::NativeMaskPair{dst:126,src:14,wqm:false}),
        n(16,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[2;4]}),n(20,Instruction::EndProgram)];
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_ok());
    nodes[3].instruction=Instruction::ScalarNop{cycles:0};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
    nodes[3].instruction=Instruction::NativeMaskPair{dst:126,src:16,wqm:false};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
    nodes[3].instruction=Instruction::NativeMaskPair{dst:126,src:14,wqm:false};
    nodes[2].instruction=Instruction::MoveB32{dst:2,src:VectorSource::Scalar(14)};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v53_raster_mask_and(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let mut nodes=[n(0,Instruction::NativeMaskPair{dst:14,src:126,wqm:false}),
        n(4,Instruction::NativeMaskPair{dst:126,src:126,wqm:true}),
        n(8,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(12,Instruction::NativeMaskLogic{dst:126,src0:126,src1:14,op:0}),
        n(16,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[2;4]}),n(20,Instruction::EndProgram)];
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_ok());
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:14,src1:126,op:0};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_ok());
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:126,src1:16,op:0};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:126,src1:14,op:1};
    assert!(lift(Stage::Pixel,&nodes,24,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v81_generic_masklogic_or_combines_saved_masks(){
    // The measured guest PS shape: two EXEC saves, then
    // s_or_b64 s[0:1], s[0:1], s[2:3], then EXEC restored from s[0:1].
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let mut nodes=[n(0,Instruction::NativeMaskPair{dst:0,src:126,wqm:false}),
        n(4,Instruction::NativeMaskPair{dst:2,src:126,wqm:false}),
        n(8,Instruction::NativeMaskLogic{dst:0,src0:0,src1:2,op:1}),
        n(12,Instruction::NativeMaskLogic{dst:126,src0:126,src1:0,op:0}),
        n(16,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x3f800000)}),
        n(20,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[2;4]}),n(24,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,28,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::Binary(Binary::Vector(VectorBinary::MaxF32),_,_))));
    // Restoring from a pair that was never saved stays rejected.
    nodes[3].instruction=Instruction::NativeMaskLogic{dst:126,src0:126,src1:4,op:0};
    assert!(lift(Stage::Pixel,&nodes,28,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v81_generic_masklogic_or_bound_data(){
    // Same opcode on bound scalar halves lowers as data, not masks.
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let mov=|dst:u8,bits:u32|Instruction::ScalarUnary{op:xenora_decoder::ScalarUnaryOp::MovB32,dst,src:xenora_decoder::ScalarSource::Immediate(bits)};
    let nodes=[n(0,mov(0,0x3f800000)),n(4,mov(1,0)),n(8,mov(2,0x40000000)),n(12,mov(3,0)),
        n(16,Instruction::NativeMaskLogic{dst:0,src0:0,src1:2,op:1}),
        n(20,Instruction::MoveB32{dst:2,src:VectorSource::Scalar(0)}),
        n(24,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[2;4]}),n(28,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,32,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::ScalarAlu(xenora_decoder::ScalarAluOp::OrB32,_,_))));
    let mut bad=nodes;
    bad[4].instruction=Instruction::NativeMaskLogic{dst:0,src0:0,src1:2,op:9};
    assert!(lift(Stage::Pixel,&bad,32,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v55_implicit_sample_emission(){
    // Isolate emission from the separate descriptor-binding proof.
    let mut stage=StageIr::default();
    let u=stage.push(Some(0),Op::Constant(0x3e800000));
    let v=stage.push(Some(4),Op::Constant(0x3f000000));
    stage.push(Some(8),Op::Sample2dImplicit{u,v,texture_index:0,sampler_index:0});
    let mut ir=String::new();let mut msl=String::new();emit_values(&stage,&mut ir,&mut msl);
    assert!(msl.contains(".sample(samp0, float2("));assert!(!msl.contains("level("));
}

#[cfg(test)]
#[test]
fn phoenix_v58_timed_descriptor_lift(){
    let abi=GraphicsAbi{indexed_cbvs: Vec::new(), constant_buffers:vec![ConstantBuffer{slot:1,size:16}],scalar_buffers:vec![ScalarBuffer{sgpr:8,slot:1}],..GraphicsAbi::default()};
    let node=|offset,byte_len,instruction|DecodedInstruction{offset,byte_len,instruction};
    let nodes=[
        node(0,4,Instruction::ScalarUnary{op:xenora_decoder::ScalarUnaryOp::MovB32,dst:9,src:xenora_decoder::ScalarSource::Immediate(0)}),
        node(4,4,Instruction::ScalarNop{cycles:0x8208}),
        node(8,4,Instruction::ScalarNop{cycles:0}),
        node(12,4,Instruction::WaitScalarLoad),
        node(16,8,Instruction::ScalarBufferLoad{dst:12,resource:8,offset:0,soffset:None,dwords:4}),
        node(24,4,Instruction::WaitScalarLoad),
        node(28,4,Instruction::MoveB32{dst:8,src:VectorSource::Scalar(12)}),
        node(32,8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8,8,8,8]}),
        node(40,4,Instruction::EndProgram),
    ];
    let ir=lift(Stage::Pixel,&nodes,44,&abi,false).unwrap();
    assert!(ir.values.iter().any(|(_,op)|matches!(op,Op::BufferLoad{slot:1,word:0})));
    let mut bad=nodes.clone();bad[3].instruction=Instruction::ScalarNop{cycles:0};
    assert!(lift(Stage::Pixel,&bad,44,&abi,false).is_err());
    let mut bad=nodes.clone();bad[1].instruction=Instruction::ScalarNop{cycles:0};
    assert!(lift(Stage::Pixel,&bad,44,&abi,false).is_err());
    assert!(lift(Stage::Pixel,&nodes,44,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v59_wait_lift(){
    let node=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[node(0,Instruction::MoveB32{dst:8,src:VectorSource::Immediate(0x3f800000)}),
        node(4,Instruction::WaitLoad),
        node(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[8;4]}),
        node(12,Instruction::NativeWaitCounts{vm:63,exp:0,lgkm:63}),node(16,Instruction::EndProgram)];
    assert!(lift(Stage::Pixel,&nodes,20,&GraphicsAbi::default(),false).is_ok());
}

#[cfg(test)]
#[test]
fn phoenix_v59_legacy_lift(){
    let raw=|w:&[u32]|w.iter().flat_map(|v|v.to_le_bytes()).collect::<Vec<_>>();
    let code=raw(&[0xbe820381,0xbe830382,0xd5070002,0x00000602,0xbf810000]);
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,&code).unwrap();
    let ir=lift(Stage::Pixel,&nodes,code.len(),&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::IntegerBinary(VectorBinary::MulLegacyF32,_,_))));
}

#[cfg(test)]
#[test]
fn phoenix_v33b_vop3_addf32_lifts(){
    // PHOENIX_V33B_VOP3: v_add_f32 v5, v5, v5 in VOP3 encoding, the shape
    // logged at PS offsets 952/960 behind the V33B wave-gate rejections.
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:8,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:5,src:VectorSource::Immediate(0x40000000)}),
        n(8,Instruction::VectorAluVop3{op:xenora_decoder::VectorAluVop3Op::AddF32,dst:5,src0:5,src1:5}),
        n(16,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[5;4]}),n(24,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,32,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::Binary(Binary::Vector(VectorBinary::AddF32),_,_))));
}

#[cfg(test)]
#[test]
fn phoenix_v59_rcp_graphics_ir() {
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:2,src:VectorSource::Immediate(0x40000000)}),
        n(4,Instruction::NativeRcpF32{dst:3,src:VectorSource::Register(2)}),
        n(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[3;4]}),n(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::F32Reciprocal(..))));
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains("1.0f /"));
}

#[cfg(test)]
#[test]
fn phoenix_v59_masks_lift(){
    let node=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[node(0,Instruction::MoveB32{dst:7,src:VectorSource::Immediate(0x40000000)}),
        node(4,Instruction::VectorCompare{op:xenora_decoder::VectorCompareOp::CmpLtF32,src0:VectorSource::Immediate(0),src1:7}),
        node(8,Instruction::NativeCndmaskImmediate{dst:8,src0:0x3f800000,src1:0}),node(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains(" < "));assert!(msl.contains(" != 0.0f"));
    let mut bad=nodes;bad[1].instruction=Instruction::VectorNop;
    assert!(lift(Stage::Pixel,&bad,16,&GraphicsAbi::default(),false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_exec_pending_materializes_intervening_writes(){
    // Measured 709-PS sequence (offsets in comments): maskpair save,
    // v_cmpx_lt_f32 sets EXEC, pure-VGPR chain under the pending
    // predicate, s_andn2_b64 exec,s[0:1],exec flips it, one more
    // masked write, EXEC restore. Intervening writes must lift as
    // LaneSelect(pending, old, new) so predicate-off lanes keep the
    // pre-cmpx value; the exported v2 is the complement-phase write
    // selected by the andn2 combined predicate.
    let words=|ws:&[u32]|ws.iter().flat_map(|w|w.to_le_bytes()).collect::<Vec<_>>();
    let code=words(&[
        0x0e0402f2, // (prologue) v_mov_b32 v2, 1.0
        0x0e0802f2, // (prologue) v_mov_b32 v4, 1.0
        0xbe80047e, // @4000 s_mov_b64 s[0:1], exec
        0x7c2204ff, 0x3b4d2e1c, // @4004 v_cmpx_lt_f32 lit, v4
        0x7e044f02, // @4012 v_log_f32 v2, v2
        0xbe8203ff, 0x3f870a3d, // @4016 s_mov_b32 s2, lit
        0x0e0404ff, 0x3ed55555, // @4024 v_mov_b32 v2, lit
        0x7e044b02, // @4032 v_exp_f32 v2, v2
        0xd54b0002, 0x03fc0502, 0xbd6147ae, // @4036 v_fma_f32 v2, v2, s2, lit (12B)
        0x8afe7e00, // @4048 s_andn2_b64 exec, s[0:1], exec
        0x0e0404ff, 0x414eb852, // @4052 v_mov_b32 v2, lit
        0xbefe0400, // @4060 s_mov_b64 exec, s[0:1]
        0xf8001c0f, 0x00000202, // exp mrt0, v2, v2 (done)
        0xbf810000,
    ]);
    let nodes=xenora_decoder::decode(Architecture::Gfx1030,&code).unwrap();
    let ir=lift(Stage::Pixel,&nodes,code.len(),&GraphicsAbi::default(),false).unwrap();
    let pred_idx=ir.values.iter().position(|(_,o)|matches!(o,Op::F32Predicate(xenora_decoder::VectorCompareOp::CmpLtF32,_,_))).expect("cmpx predicate");
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::LaneSelect(p,_,_) if p.0==pred_idx)),"intervening write materialized on cmpx predicate: {:?}",ir.values);
    // The complement-phase write (@4052 literal) is selected by the
    // andn2 combined predicate (a MinF32 binary), and the exported
    // color carries that same selected value.
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::LaneSelect(p,_,n)
        if matches!(ir.values[p.0].1,Op::Binary(Binary::Vector(xenora_decoder::VectorBinary::MinF32),_,_))
        && (matches!(ir.values[n.0].1,Op::Constant(0x414eb852))
            || matches!(&ir.values[n.0].1,Op::IntegerBinary(_,a,b) if matches!(ir.values[a.0].1,Op::Constant(0x414eb852)) || matches!(ir.values[b.0].1,Op::Constant(0x414eb852)))))),"complement-phase select structure: {:?}",ir.values);
    let exported=ir.colors[0].as_ref().expect("color export");
    assert!(matches!(&ir.values[exported.values[0].0].1,Op::ExportHalf(v,false) if matches!(ir.values[v.0].1,Op::LaneSelect(..))),"exported v2 is the materialized select: {:?}",ir.values[exported.values[0].0].1);
    // Negative: an intervening write whose destination has no
    // pre-bound value rejects (no invented zero). Constructed log
    // word 0x7e124f04 = v_log_f32 v9, v4 (dst9 never defined).
    let bad=words(&[0x0e0802f2,0x7c2204ff,0x3b4d2e1c,0x7e124f04,0xbf880002,0xbf800000,0xbf800000,0xf8001c0f,0x00000404,0xbf810000]);
    let bad_nodes=xenora_decoder::decode(Architecture::Gfx1030,&bad).unwrap();
    assert!(lift(Stage::Pixel,&bad_nodes,bad.len(),&GraphicsAbi::default(),false).is_err(),"unbound intervening write must reject");
    // Negative: an EXEC-pair writer that is not a consumer breaks
    // immediacy (s_mov_b32 s126, 0 between compare and branch).
    let bad2=words(&[0x0e0802f2,0x7da40704,0xbefe0380,0xbf880002,0xbf800000,0xbf800000,0xf800180f,0x04040404,0xbf810000]);
    let bad2_nodes=xenora_decoder::decode(Architecture::Gfx1030,&bad2).unwrap();
    assert!(lift(Stage::Pixel,&bad2_nodes,bad2.len(),&GraphicsAbi::default(),false).is_err(),"EXEC writer while pending must reject");
}

#[cfg(test)]
#[test]
fn phoenix_v60_indexed_cbv_lift(){
    let abi=GraphicsAbi{constant_buffers:vec![ConstantBuffer{slot:1,size:65536}],scalar_buffers:vec![ScalarBuffer{sgpr:0,slot:1}],indexed_cbvs:vec![0],..GraphicsAbi::default()};
    let n=|offset,byte_len,instruction|DecodedInstruction{offset,byte_len,instruction};
    let nodes=[n(0,4,Instruction::MoveB32{dst:6,src:VectorSource::Immediate(3)}),
        n(4,8,Instruction::BufferLoad{data:6,index:6,resource:0,width:xenora_decoder::BufferLoadWidth::Dwordx4}),
        n(12,4,Instruction::WaitLoad),n(16,8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[6,7,8,9]}),n(24,4,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,28,&abi,false).unwrap();
    let mut txt=String::new();let mut msl=String::new();emit_values(&ir,&mut txt,&mut msl);
    assert!(msl.contains("< 4096u"));assert!(msl.contains("* 4u + 3u"));
    assert_eq!(ir.values.iter().filter(|(_,x)|matches!(x,Op::IndexedCbvLoad{..})).count(),4);
    let mut bad=abi.clone();bad.indexed_cbvs.clear();assert!(lift(Stage::Pixel,&nodes,28,&bad,false).is_err());
    let mut bad=abi;bad.constant_buffers[0].size=16;assert!(lift(Stage::Pixel,&nodes,28,&bad,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v62_mixed_f32_lift(){
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::MoveB32{dst:4,src:VectorSource::Immediate(0xc0000000)}),
        n(4,Instruction::NativeBinaryF32Vop3{op:xenora_decoder::VectorAluVop3Op::SubF32,dst:5,src0:VectorSource::Immediate(0x3f800000),src1:VectorSource::Register(4),abs:2,neg:0,omod:0,clamp:false}),
        n(8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[5;4]}),n(12,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,16,&GraphicsAbi::default(),false).unwrap();
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::F32SourceModifier(_,true,false))));
    assert!(ir.values.iter().any(|(_,o)|matches!(o,Op::IntegerBinary(VectorBinary::SubF32,_,_))));
    let mut text=String::new();let mut msl=String::new();emit_values(&ir,&mut text,&mut msl);
    assert!(msl.contains("0x7fffffffu"));
}


#[cfg(test)]
#[test]
fn phoenix_v65_scalar_ssa_and_dynamic_cbv(){
    use xenora_decoder::{ScalarAluOp,ScalarSource,ScalarUnaryOp};
    let abi=GraphicsAbi{constant_buffers:vec![ConstantBuffer{slot:1,size:65536},ConstantBuffer{slot:2,size:4}],scalar_buffers:vec![ScalarBuffer{sgpr:0,slot:1}],scalar_constants:vec![ScalarConstant{sgpr:12,slot:2,word:0}],..GraphicsAbi::default()};
    let n=|offset,instruction|DecodedInstruction{offset,byte_len:4,instruction};
    let nodes=[n(0,Instruction::ScalarAlu{op:ScalarAluOp::LshlB32,dst:14,src0:ScalarSource::Register(12),src1:ScalarSource::Immediate(4)}),
        n(4,Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:15,src:ScalarSource::Register(14)}),
        n(8,Instruction::ScalarBufferLoad{dst:8,resource:0,offset:0,soffset:Some(15),dwords:4}),
        n(12,Instruction::WaitScalarLoad),n(16,Instruction::MoveB32{dst:6,src:VectorSource::Scalar(8)}),
        n(20,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[6;4]}),n(24,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,28,&abi,false).unwrap();
    assert!(ir.values.iter().any(|(_,op)|matches!(op,Op::ScalarAlu(ScalarAluOp::LshlB32,..))));
    assert_eq!(ir.values.iter().filter(|(_,op)|matches!(op,Op::DynamicCbvWord{..})).count(),4);
    let mut txt=String::new();let mut msl=String::new();emit_values(&ir,&mut txt,&mut msl);
    assert!(msl.contains("<<"));assert!(msl.contains("65532ul"));
    let mut bad=nodes;bad[3].instruction=Instruction::VectorNop;
    assert!(lift(Stage::Pixel,&bad,28,&abi,false).is_err());
    let mut bad=nodes;bad[1].instruction=Instruction::ScalarUnary{op:ScalarUnaryOp::MovB32,dst:2,src:ScalarSource::Register(14)};
    assert!(lift(Stage::Pixel,&bad,28,&abi,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v66_dynamic_root_pointer_lift(){
    use xenora_decoder::{ScalarAluOp,ScalarSource};
    let abi=GraphicsAbi{constant_buffers:vec![ConstantBuffer{slot:1,size:65536},ConstantBuffer{slot:2,size:4}],scalar_buffers:vec![ScalarBuffer{sgpr:16,slot:1}],scalar_constants:vec![ScalarConstant{sgpr:2,slot:2,word:0}],..GraphicsAbi::default()};
    let n=|offset,byte_len,instruction|DecodedInstruction{offset,byte_len,instruction};
    let nodes=[n(0,4,Instruction::ScalarAlu{op:ScalarAluOp::LshlB32,dst:14,src0:ScalarSource::Register(2),src1:ScalarSource::Immediate(4)}),
        n(4,8,Instruction::NativeScalarPointerLoadReg{dst:0,base:16,offset:8,soffset:14,dwords:4}),
        n(12,4,Instruction::WaitScalarLoad),n(16,4,Instruction::MoveB32{dst:6,src:VectorSource::Scalar(3)}),
        n(20,8,Instruction::Export{target:ExportTarget::RenderTarget{index:0,done:true},sources:[6;4]}),n(28,4,Instruction::EndProgram)];
    let ir=lift(Stage::Pixel,&nodes,32,&abi,false).unwrap();
    let words:Vec<u32>=ir.values.iter().filter_map(|(_,op)|match op{Op::DynamicCbvWord{slot:1,displacement,..}=>Some(*displacement),_=>None}).collect();
    assert_eq!(words,[8,12,16,20]);
    // Reading the result before s_waitcnt is rejected.
    let mut bad=nodes;bad[2].instruction=Instruction::VectorNop;assert!(lift(Stage::Pixel,&bad,32,&abi,false).is_err());
    // A static-extent (non-window) binding is not a dynamic root.
    let mut small=abi.clone();small.constant_buffers[0].size=256;assert!(lift(Stage::Pixel,&nodes,32,&small,false).is_err());
    // An unbound base pair is never treated as a root.
    let mut unbound=abi;unbound.scalar_buffers[0].sgpr=20;assert!(lift(Stage::Pixel,&nodes,32,&unbound,false).is_err());
}

#[cfg(test)]
#[test]
fn phoenix_v77d_dead_interp_first_phase_scratch() {
    // V77D_DEAD_INTERP_SCRATCH: a first phase whose destination is
    // overwritten unread, unconditionally and in straight-line code,
    // before any second phase is dead scratch: it must lift without
    // emitting interpolation and without requiring pairing. (Xenora's
    // decoder has no f16 interpolation forms, only the f32 p1/p2 pair,
    // so the f32 pending scratch is the slice exercised here.)
    let n = |offset, instruction| DecodedInstruction { offset, byte_len: 4, instruction };
    let p1 = Instruction::Interpolate { phase: InterpolationPhase::First, dst: 8, coordinate: 0, attribute: 0, component: 0 };
    let p2 = Instruction::Interpolate { phase: InterpolationPhase::Second, dst: 8, coordinate: 1, attribute: 0, component: 0 };
    let mov8 = Instruction::MoveB32 { dst: 8, src: VectorSource::Immediate(0x3f80_0000) };
    let exp8 = Instruction::Export { target: ExportTarget::RenderTarget { index: 0, done: true }, sources: [8, 8, 8, 8] };
    let end = Instruction::EndProgram;
    let interp_count = |ir: &StageIr| ir.values.iter().filter(|(_, op)| matches!(op, Op::Interpolate(0, 0))).count();

    // Dead first phase: overwritten before any read or second phase.
    let dead = [n(0, p1), n(4, mov8), n(8, exp8), n(12, end)];
    let ir = lift(Stage::Pixel, &dead, 16, &GraphicsAbi::default(), false)
        .expect("dead p1 scratch overwrite lifts");
    assert_eq!(interp_count(&ir), 0, "dead p1 emits no interpolation");

    // Dead first phase, then a fresh pair on the same destination.
    let redefined = [n(0, p1), n(4, mov8), n(8, p1), n(12, p2), n(16, exp8), n(20, end)];
    let ir = lift(Stage::Pixel, &redefined, 24, &GraphicsAbi::default(), false)
        .expect("dead p1 followed by a fresh pair lifts");
    assert_eq!(interp_count(&ir), 1, "only the fresh pair interpolates");

    // Ordinary pair is unchanged: exactly one interpolation.
    let pair = [n(0, p1), n(4, p2), n(8, exp8), n(12, end)];
    let ir = lift(Stage::Pixel, &pair, 16, &GraphicsAbi::default(), false).expect("ordinary pair lifts");
    assert_eq!(interp_count(&ir), 1);

    // Refusals preserved: a read of the partial before the overwrite.
    let read_first = [
        n(0, p1),
        n(4, Instruction::MoveB32 { dst: 9, src: VectorSource::Register(8) }),
        n(8, mov8),
        n(12, exp8),
        n(16, end),
    ];
    assert!(lift(Stage::Pixel, &read_first, 20, &GraphicsAbi::default(), false).is_err());

    // Refusals preserved: overwrite then the second phase. The second
    // phase would add its J term to the overwriting value, which
    // Metal's fully interpolated parameter cannot express.
    let live_accumulator = [n(0, p1), n(4, mov8), n(8, p2), n(12, exp8), n(16, end)];
    assert!(lift(Stage::Pixel, &live_accumulator, 20, &GraphicsAbi::default(), false).is_err());

    // Refusals preserved: unpaired first phase at program end, and a
    // second phase with no first phase.
    let unpaired = [n(0, p1), n(4, exp8), n(8, end)];
    assert!(lift(Stage::Pixel, &unpaired, 12, &GraphicsAbi::default(), false).is_err());
    let lone_p2 = [n(0, p2), n(4, exp8), n(8, end)];
    assert!(lift(Stage::Pixel, &lone_p2, 12, &GraphicsAbi::default(), false).is_err());

    // Refusals preserved: a branch between the phase and the overwrite
    // makes the overwrite conditional, so deadness is not provable.
    let branched = [n(0, p1), n(4, Instruction::Branch { target: 8 }), n(8, mov8), n(12, exp8), n(16, end)];
    assert!(lift(Stage::Pixel, &branched, 20, &GraphicsAbi::default(), false).is_err());
}

#[test]
fn phoenix_v77d_forward_diamond_lifts_and_rejects() {
    use xenora_decoder::{ScalarSource, ScalarUnaryOp, VectorAluOp, VectorCompareOp};
    // This test sits at module level like the dead-interp test above it,
    // so it calls the 5-argument lifter directly.
    let instruction = |offset: usize, instruction: Instruction| DecodedInstruction {
        offset,
        byte_len: 4,
        instruction,
    };
    let run = |stage: Stage, prog: &[DecodedInstruction], len: usize| {
        lift(stage, prog, len, &GraphicsAbi::synthetic(), true)
    };
    let mov = |offset: usize, dst: u8, bits: u32| {
        instruction(
            offset,
            Instruction::MoveB32 {
                dst,
                src: VectorSource::Immediate(bits),
            },
        )
    };
    let smov = |offset: usize, dst: u8, bits: u32| {
        instruction(
            offset,
            Instruction::ScalarUnary {
                op: ScalarUnaryOp::MovB32,
                dst,
                src: ScalarSource::Immediate(bits),
            },
        )
    };
    let cmp89 = instruction(
        12,
        Instruction::VectorCompare {
            op: VectorCompareOp::CmpLtF32,
            src0: VectorSource::Register(8),
            src1: 9,
        },
    );
    let export = |offset: usize, sources: [u8; 4]| {
        instruction(
            offset,
            Instruction::Export {
                target: ExportTarget::RenderTarget { index: 0, done: true },
                sources,
            },
        )
    };

    // Forward diamond (the guest shape blocking 204 pixel pipelines:
    // BranchVccZero over the then arm to the alternate arm, then arm
    // ends in s_branch to the join). Then writes v8 and s30; alternate
    // writes v8, v9 and s30 differently. Join must select per lane.
    let diamond = vec![
        mov(0, 8, 0x3f80_0000),
        mov(4, 9, 0x4000_0000),
        mov(8, 10, 0),
        cmp89,
        instruction(16, Instruction::BranchVccZero { target: 32 }),
        mov(20, 8, 0x4120_0000),
        smov(24, 30, 7),
        instruction(28, Instruction::Branch { target: 44 }),
        mov(32, 8, 0x41a0_0000),
        mov(36, 9, 0x41f0_0000),
        smov(40, 30, 9),
        mov(44, 11, 0),
        instruction(
            48,
            Instruction::MoveB32 {
                dst: 11,
                src: VectorSource::Scalar(30),
            },
        ),
        export(52, [8, 9, 11, 11]),
        instruction(56, Instruction::EndProgram),
    ];
    let ir = run(Stage::Pixel, &diamond, 60).expect("forward diamond lifts");
    let selects = ir
        .values
        .iter()
        .filter(|(_, op)| matches!(op, Op::LaneSelect(..)))
        .count();
    assert!(selects >= 3, "then/alternate/join selects present: {selects}");

    // Diamond with a loop inside the alternate arm (as in the guest
    // shader, whose alternate arm carries the accumulation loop).
    let diamond_loop = vec![
        mov(0, 8, 0),
        instruction(
            4,
            Instruction::MoveB32 {
                dst: 9,
                src: VectorSource::Immediate(0x3f80_0000),
            },
        ),
        instruction(
            8,
            Instruction::MoveB32 {
                dst: 10,
                src: VectorSource::Immediate(0x4040_0000),
            },
        ),
        instruction(
            12,
            Instruction::VectorCompare {
                op: VectorCompareOp::CmpLtF32,
                src0: VectorSource::Register(8),
                src1: 10,
            },
        ),
        instruction(16, Instruction::BranchVccZero { target: 32 }),
        mov(20, 8, 0x40e0_0000),
        smov(24, 30, 7),
        instruction(28, Instruction::Branch { target: 60 }),
        mov(32, 12, 0),
        instruction(
            36,
            Instruction::VectorAlu {
                op: VectorAluOp::AddF32,
                dst: 12,
                src0: VectorSource::Register(12),
                src1: 9,
            },
        ),
        instruction(
            40,
            Instruction::VectorAlu {
                op: VectorAluOp::AddF32,
                dst: 8,
                src0: VectorSource::Register(8),
                src1: 9,
            },
        ),
        instruction(
            44,
            Instruction::VectorCompare {
                op: VectorCompareOp::CmpLtF32,
                src0: VectorSource::Register(12),
                src1: 10,
            },
        ),
        instruction(48, Instruction::BranchVccNonzero { target: 36 }),
        instruction(52, Instruction::ScalarNop { cycles: 0 }),
        instruction(56, Instruction::VectorNop),
        instruction(60, Instruction::EndProgram),
    ];
    let ir = run(Stage::Vertex, &diamond_loop, 64).expect("diamond with alternate-arm loop lifts");
    assert!(ir.values.iter().any(|(_, v)| matches!(v, Op::LoopBegin)));
    assert!(ir
        .values
        .iter()
        .any(|(_, v)| matches!(v, Op::LoopBackedge { continue_when_nonzero: true, .. })));

    // Refusal preserved: diamond join target is not an instruction
    // boundary (46 is not a decoded offset).
    let mut bad_boundary = diamond.clone();
    bad_boundary[7].instruction = Instruction::Branch { target: 46 };
    assert!(run(Stage::Pixel, &bad_boundary, 60).is_err());

    // Refusal preserved: an unconditional branch inside a divergent
    // region to past the frame target when the alternate arm does not
    // start at the next instruction still crosses the region.
    let crossing = vec![
        mov(0, 8, 0x3f80_0000),
        mov(4, 9, 0x4000_0000),
        cmp89.clone(),
        instruction(16, Instruction::BranchVccZero { target: 40 }),
        mov(20, 8, 0x4120_0000),
        instruction(24, Instruction::Branch { target: 44 }),
        mov(28, 8, 0x41a0_0000),
        mov(32, 9, 0x41f0_0000),
        mov(36, 10, 0x4200_0000),
        mov(40, 10, 0x4210_0000),
        export(44, [8, 9, 10, 10]),
        instruction(48, Instruction::EndProgram),
    ];
    assert!(run(Stage::Pixel, &crossing, 52).is_err());

    // Branch to the immediately following instruction inside a
    // divergent region is a no-op and lifts.
    let next_block = vec![
        mov(0, 8, 0x3f80_0000),
        mov(4, 9, 0x4000_0000),
        cmp89,
        instruction(16, Instruction::BranchVccZero { target: 36 }),
        instruction(20, Instruction::Branch { target: 24 }),
        mov(24, 8, 0x4120_0000),
        instruction(28, Instruction::ScalarNop { cycles: 0 }),
        instruction(32, Instruction::VectorNop),
        export(36, [8, 9, 8, 8]),
        instruction(40, Instruction::EndProgram),
    ];
    run(Stage::Pixel, &next_block, 44).expect("branch to next instruction inside a region lifts");
}
