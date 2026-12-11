impl fmt::Display for Instruction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mnemonic = self.mnemonic();
        let dpp = matches!(
            self,
            Self::MoveB32 {
                src: VectorSource::Dpp(_),
                ..
            } | Self::VectorUnary {
                src: VectorSource::Dpp(_),
                ..
            } | Self::VectorAlu {
                src0: VectorSource::Dpp(_),
                ..
            }
        );
        if dpp {
            write!(
                formatter,
                "{}_dpp",
                mnemonic.strip_suffix("_e32").unwrap_or(mnemonic)
            )?;
        } else {
            formatter.write_str(mnemonic)?;
        }
        match *self {
            Self::BufferLoad {
                data,
                index,
                resource,
                width,
            } => {
                let last = u16::from(resource) + 3;
                let span = match width {
                    BufferLoadWidth::Dwordx2 => 1,
                    BufferLoadWidth::Dwordx4 => 3,
                    _ => 0,
                };
                if span == 0 {
                    write!(
                        formatter,
                        " v{data}, v{index}, s[{resource}:{last}], 0 idxen"
                    )
                } else {
                    write!(
                        formatter,
                        " v[{data}:{}], v{index}, s[{resource}:{last}], 0 idxen",
                        u16::from(data) + span
                    )
                }
            }
            Self::BufferStore {
                data,
                index,
                resource,
                width,
            } => {
                let last = u16::from(resource) + 3;
                let span = match width {
                    BufferStoreWidth::Dwordx2 => 1,
                    BufferStoreWidth::Dwordx4 => 3,
                    _ => 0,
                };
                if span == 0 {
                    write!(
                        formatter,
                        " v{data}, v{index}, s[{resource}:{last}], 0 idxen"
                    )
                } else {
                    write!(
                        formatter,
                        " v[{data}:{}], v{index}, s[{resource}:{last}], 0 idxen",
                        u16::from(data) + span
                    )
                }
            }
            Self::TypedBufferLoad {
                data,
                index,
                resource,
                width,
                format,
            }
            | Self::TypedBufferStore {
                data,
                index,
                resource,
                width,
                format,
            } => {
                let last = u16::from(resource) + 3;
                let span = width.components() - 1;
                let register = if span == 0 {
                    format!("v{data}")
                } else {
                    format!("v[{data}:{}]", u16::from(data) + u16::from(span))
                };
                write!(
                    formatter,
                    " {register}, v{index}, s[{resource}:{last}], 0 format:[{}] idxen",
                    format.llvm_name()
                )
            }
            Self::BufferAtomicAdd {
                data,
                index,
                resource,
                returning,
            } => {
                let last = u16::from(resource) + 3;
                write!(
                    formatter,
                    " v{data}, v{index}, s[{resource}:{last}], 0 idxen{}",
                    if returning { " glc" } else { "" }
                )
            }
            Self::BufferAtomicCmpSwap {
                data,
                index,
                resource,
                returning,
            } => {
                let last = u16::from(resource) + 3;
                write!(
                    formatter,
                    " v[{data}:{}], v{index}, s[{resource}:{last}], 0 idxen{}",
                    u16::from(data) + 1,
                    if returning { " glc" } else { "" }
                )
            }
            Self::DataShareWrite {
                addr,
                data0,
                offset,
            }
            | Self::DataShareWriteNarrow {
                addr,
                data0,
                offset,
                ..
            }
            | Self::DataShareWriteD16High {
                addr,
                data0,
                offset,
                ..
            } => {
                write!(formatter, " v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareSwizzle { dst, data, pattern } => {
                write!(formatter, " v{dst}, v{data}")?;
                if pattern != 0 {
                    write!(formatter, " offset:{pattern}")?;
                }
                Ok(())
            }
            Self::DataSharePermute {
                dst,
                addr,
                data0,
                offset,
                ..
            } => {
                write!(formatter, " v{dst}, v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareWriteAddTid { data0, offset }
            | Self::DataShareReadAddTid { dst: data0, offset } => {
                write!(formatter, " v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareWriteWide {
                addr,
                data0,
                offset,
                width,
            } => {
                let last = u16::from(data0) + u16::from(width.dwords()) - 1;
                write!(formatter, " v{addr}, v[{data0}:{last}]")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareWrite2Wide {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                ..
            } => {
                write!(
                    formatter,
                    " v{addr}, v[{data0}:{}], v[{data1}:{}]",
                    u16::from(data0) + 1,
                    u16::from(data1) + 1
                )?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareWrite2 {
                addr,
                data0,
                data1,
                offset0,
                offset1,
                ..
            } => {
                write!(formatter, " v{addr}, v{data0}, v{data1}")?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareRead { dst, addr, offset }
            | Self::DataShareReadNarrow {
                dst, addr, offset, ..
            }
            | Self::DataShareReadD16 {
                dst, addr, offset, ..
            } => {
                write!(formatter, " v{dst}, v{addr}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareReadWide {
                dst,
                addr,
                offset,
                width,
            } => {
                let last = u16::from(dst) + u16::from(width.dwords()) - 1;
                write!(formatter, " v[{dst}:{last}], v{addr}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareRead2Wide {
                dst,
                addr,
                offset0,
                offset1,
                ..
            } => {
                write!(formatter, " v[{dst}:{}], v{addr}", u16::from(dst) + 3)?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareRead2 {
                dst,
                addr,
                offset0,
                offset1,
                ..
            } => {
                write!(formatter, " v[{dst}:{}], v{addr}", u16::from(dst) + 1)?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicAdd {
                addr,
                data0,
                offset,
            } => {
                write!(formatter, " v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicAddReturn {
                dst,
                addr,
                data0,
                offset,
            } => {
                write!(formatter, " v{dst}, v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicAddF32 {
                dst,
                addr,
                data0,
                offset,
            }
            | Self::DataShareAtomicBitwise {
                dst,
                addr,
                data0,
                offset,
                ..
            }
            | Self::DataShareAtomicMinMax {
                dst,
                addr,
                data0,
                offset,
                ..
            }
            | Self::DataShareAtomicArithmetic {
                dst,
                addr,
                data0,
                offset,
                ..
            } => {
                if let Some(dst) = dst {
                    write!(formatter, " v{dst},")?;
                }
                write!(formatter, " v{addr}, v{data0}")?;
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicExchange {
                dst,
                addr,
                data0,
                data1,
                offset,
                ..
            } => {
                if let Some(dst) = dst {
                    write!(formatter, " v{dst},")?;
                }
                write!(formatter, " v{addr}, v{data0}")?;
                if let Some(data1) = data1 {
                    write!(formatter, ", v{data1}")?;
                }
                if offset != 0 {
                    write!(formatter, " offset:{offset}")?;
                }
                Ok(())
            }
            Self::DataShareAtomicExchange2 {
                dst,
                addr,
                data0,
                data1,
                offset0,
                offset1,
                ..
            } => {
                write!(
                    formatter,
                    " v[{dst}:{}], v{addr}, v{data0}, v{data1}",
                    u16::from(dst) + 1
                )?;
                if offset0 != 0 {
                    write!(formatter, " offset0:{offset0}")?;
                }
                if offset1 != 0 {
                    write!(formatter, " offset1:{offset1}")?;
                }
                Ok(())
            }
            Self::Barrier => Ok(()),
            Self::ScratchLoadUbyte { data, addr, imm }
            | Self::ScratchLoadSbyte { data, addr, imm }
            | Self::ScratchLoadUshort { data, addr, imm }
            | Self::ScratchLoadSshort { data, addr, imm }
            | Self::ScratchLoadDword { data, addr, imm } => {
                write!(formatter, " v{data}, v{addr}, off")?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::ScratchLoadDwordx2 { data, addr, imm }
            | Self::ScratchLoadDwordx3 { data, addr, imm }
            | Self::ScratchLoadDwordx4 { data, addr, imm } => {
                let extra = match self {
                    Self::ScratchLoadDwordx2 { .. } => 1,
                    Self::ScratchLoadDwordx3 { .. } => 2,
                    _ => 3,
                };
                write!(
                    formatter,
                    " v[{data}:{}], v{addr}, off",
                    u16::from(data) + extra
                )?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::ScratchStoreByte { data, addr, imm }
            | Self::ScratchStoreShort { data, addr, imm }
            | Self::ScratchStoreDword { data, addr, imm } => {
                write!(formatter, " v{addr}, v{data}, off")?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::ScratchStoreDwordx2 { data, addr, imm }
            | Self::ScratchStoreDwordx3 { data, addr, imm }
            | Self::ScratchStoreDwordx4 { data, addr, imm } => {
                let extra = match self {
                    Self::ScratchStoreDwordx2 { .. } => 1,
                    Self::ScratchStoreDwordx3 { .. } => 2,
                    _ => 3,
                };
                write!(
                    formatter,
                    " v{addr}, v[{data}:{}], off",
                    u16::from(data) + extra
                )?;
                if imm != 0 {
                    write!(formatter, " offset:{imm}")?;
                }
                Ok(())
            }
            Self::FlatLoadDword { data, addr } | Self::GlobalLoadDword { data, addr } => {
                let suffix = if matches!(self, Self::GlobalLoadDword { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v{data}, v[{addr}:{}]{suffix}",
                    u16::from(addr) + 1
                )
            }
            Self::FlatLoadDwordx4 { data, addr } | Self::GlobalLoadDwordx4 { data, addr } => {
                let suffix = if matches!(self, Self::GlobalLoadDwordx4 { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v[{data}:{}], v[{addr}:{}]{suffix}",
                    u16::from(data) + 3,
                    u16::from(addr) + 1
                )
            }
            Self::FlatStoreDword { data, addr } | Self::GlobalStoreDword { data, addr } => {
                let suffix = if matches!(self, Self::GlobalStoreDword { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v[{addr}:{}], v{data}{suffix}",
                    u16::from(addr) + 1
                )
            }
            Self::FlatStoreDwordx4 { data, addr } | Self::GlobalStoreDwordx4 { data, addr } => {
                let suffix = if matches!(self, Self::GlobalStoreDwordx4 { .. }) {
                    ", off"
                } else {
                    ""
                };
                write!(
                    formatter,
                    " v[{addr}:{}], v[{data}:{}]{suffix}",
                    u16::from(addr) + 1,
                    u16::from(data) + 3
                )
            }
            Self::WaitLoad => formatter.write_str(" vmcnt(0)"),
            Self::WaitScalarLoad => formatter.write_str(" lgkmcnt(0)"),
            Self::NativeScalarAddF32 { dst,src0,src1 } => write!(formatter," v{dst}, s{src0}, s{src1}"),
            Self::NativeCndmaskImmediate { dst,src0,src1 } => write!(formatter," v{dst}, {src0}, {src1}, vcc"),
            Self::NativeReadLane { dst,src,lane } => write!(formatter," s{dst}, v{src}, {lane}"),
            Self::NativeCmpxEqU32 { src } => write!(formatter," 0, v{src}"),
            Self::NativeCmpxEqU32Mixed { src0,src1 } => write!(formatter," {src0}, v{src1}"),
            Self::NativeCmpxF32 { src0,src1,.. } => write!(formatter," {src0}, v{src1}"),
            Self::NativeImageSample2d { dst,coords,resource,sampler,dmask } => write!(formatter," v{dst}, {coords:?}, s{resource}, s{sampler} dmask:{dmask:#x}"),
            Self::NativeImageSample2dArray { dst,coords,resource,sampler,dmask } => write!(formatter," v{dst}, {coords:?}, s{resource}, s{sampler} dmask:{dmask:#x}"),
            Self::NativeScalarPointerLoadReg { dst,base,offset,soffset,dwords } => write!(formatter," s[{dst}:{}], s[{base}:{}], s{soffset} offset:{offset:#x}",u16::from(dst)+u16::from(dwords)-1,u16::from(base)+1),
            Self::NativeNullMove => write!(formatter," null, 0"),
            Self::NativeFmacF32 { dst,src0,src1,.. } => write!(formatter," v{dst}, {src0}, {src1}"),
            Self::NativeFmaF32 { dst,sources,abs,neg,.. } => write!(formatter," v{dst}, {}, {}, {} abs:{abs:#x} neg:{neg:#x}",sources[0],sources[1],sources[2]),
            Self::NativeBinaryF32Vop3 { dst,src0,src1,abs,neg,.. } => write!(formatter," v{dst}, {src0}, {src1} abs:{abs:#x} neg:{neg:#x}"),
            Self::NativeMaskPair { dst,src,.. } => write!(formatter," s[{dst}:{}], s[{src}:{}]",u16::from(dst)+1,u16::from(src)+1),
            Self::NativeMaskLogic { dst,src0,src1,.. } => write!(formatter," s[{dst}:{}], s[{src0}:{}], s[{src1}:{}]",u16::from(dst)+1,u16::from(src0)+1,u16::from(src1)+1),
            Self::NativeFloatTripleMixed { dst,sources,abs,neg,.. } => write!(formatter," v{dst}, {}, {}, {} abs:{abs:#x} neg:{neg:#x}",sources[0],sources[1],sources[2]),
            Self::NativeFloatTriple { dst,sources,.. } => write!(formatter," v{dst}, v{}, v{}, v{}",sources[0],sources[1],sources[2]),
            Self::NativeExpF32 { dst,src } => write!(formatter," v{dst}, {src}"),
            Self::NativeBufferLoad4Offset { dst,address,resource } => write!(formatter," v{dst}, v{address}, s{resource} offen"),
            Self::NativeImageStore { data,coords,array,resource,dmask } => write!(formatter," v{data}, {coords:?}, s{resource} array:{array} dmask:{dmask:#x}"),
            Self::NativeWaitCounts { vm,exp,lgkm } => write!(formatter," vmcnt({vm}) expcnt({exp}) lgkmcnt({lgkm})"),
            Self::NativeSampleArrayL { dst,coord,resource,sampler,dmask } | Self::NativeGather4Lz { dst,coord,resource,sampler,dmask } => write!(formatter," v{dst}, v{coord}, s{resource}, s{sampler} dmask:{dmask:#x}"),
            Self::NativeBufferLoad3 { dst,address,resource } => write!(formatter," v{dst}, v{address}, s{resource} offen"),
            Self::NativeCompressedExport { target,sources,done,valid_mask } => write!(formatter," mrt{target}, v{}, v{} compr done:{done} vm:{valid_mask}",sources[0],sources[1]),
            Self::NativeLogF32 { dst,src } | Self::NativeRcpF32 { dst,src } | Self::NativeSqrtF32 { dst,src } | Self::NativeCosF32 { dst,src } | Self::NativeSinF32 { dst,src } => write!(formatter," v{dst}, {src}"),
            Self::NativeReadFirstLane { dst,src } => write!(formatter," s{dst}, {src}"),
            Self::NativeCmpVop3Mixed { sdst,src0,src1,.. } => write!(formatter," s{sdst}, {src0}, {src1}"),
            Self::ScalarPointerLoad { dst,base,offset,dwords } => write!(formatter," s[{dst}:{}], s[{base}:{}], {offset:#x}",u16::from(dst)+u16::from(dwords)-1,u16::from(base)+1),
            Self::VectorBinaryMixedVop3 { dst,src0,src1,.. } => write!(formatter," v{dst}, {src0}, {src1}"),
            Self::VectorMbcntVop3 { dst,src0,src1,.. } => write!(formatter," v{dst}, {src0}, {src1}"),
            Self::InterpolateMove { dst,parameter,attribute,component } => {
                let param=["p10","p20","p0"].get(usize::from(parameter)).ok_or(fmt::Error)?;
                let channel=["x","y","z","w"].get(usize::from(component)).ok_or(fmt::Error)?;
                write!(formatter," v{dst}, {param}, attr{attribute}.{channel}")
            }
            Self::ScalarBufferLoad {
                dst,
                resource,
                offset,
                soffset,
                dwords,
            } => {
                let last = u16::from(resource) + 3;
                if dwords == 1 {
                    write!(formatter, " s{dst}")?;
                } else {
                    write!(formatter, " s[{dst}:{}]", u16::from(dst + dwords) - 1)?;
                }
                write!(formatter, ", s[{resource}:{last}], ")?;
                match soffset {
                    None if offset == 0 => formatter.write_str("null"),
                    None => write!(formatter, "{offset:#x}"),
                    Some(register) if offset == 0 => write!(formatter, "s{register}"),
                    Some(register) => write!(formatter, "s{register} offset:{offset:#x}"),
                }
            }
            Self::WaitStore => formatter.write_str(" null, 0"),
            Self::MoveB32 { dst, src } | Self::VectorUnary { dst, src, .. } => {
                write!(formatter, " v{dst}, {src}")
            }
            Self::VectorSwap { dst, src, .. } => write!(formatter, " v{dst}, v{src}"),
            Self::VectorUnaryVop3 { dst, src, .. } => {
                write!(formatter, " v{dst}, v{src}")
            }
            Self::VectorIntegerMixedVop3 { dst,src0,src1,src2,.. } => write!(formatter," v{dst}, {src0}, {src1}, {src2}"),
            Self::VectorIntegerTernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}")
            }
            Self::VectorAluVop3 {
                dst, src0, src1, ..
            }
            | Self::VectorBinaryVop3 {
                dst, src0, src1, ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}")
            }
            Self::VectorCndmaskVop3 {
                dst, src0, src1, cond, ..
            } => {
                match cond {
                    CndmaskCondition::VccLo => write!(formatter, " v{dst}, {src0}, {src1}, vcc_lo"),
                    CndmaskCondition::ScalarPair(base) => write!(formatter, " v{dst}, {src0}, {src1}, s[{base}:{}]", u16::from(base) + 1),
                }
            }
            Self::VectorCarryVop3 {
                dst,
                sdst,
                src0,
                src1,
                ..
            } => {
                write!(
                    formatter,
                    " v{dst}, {}, v{src0}, v{src1}, vcc_lo",
                    ScalarDestination(sdst)
                )
            }
            Self::ScalarUnary { dst, src, .. } => {
                write!(formatter, " {}, {src}", ScalarDestination(dst))
            }
            Self::ScalarAlu {
                dst, src0, src1, ..
            } => write!(formatter, " {}, {src0}, {src1}", ScalarDestination(dst)),
            Self::ScalarCselectB64 { dst, src0, src1 } => write!(
                formatter,
                " s[{dst}:{}], {src0}, {src1}",
                u16::from(dst) + 1
            ),
            Self::ScalarCompare {
                op,
                src0: ScalarSource::Register(b0),
                src1: ScalarSource::Register(b1),
            } if op.width() == 64 => {
                write!(
                    formatter,
                    " s[{b0}:{}], s[{b1}:{}]",
                    u16::from(b0) + 1,
                    u16::from(b1) + 1
                )
            }
            Self::ScalarCompare { src0, src1, .. } => write!(formatter, " {src0}, {src1}"),
            Self::ScalarBitTest { op, src0, src1 } if op.width() == 64 => {
                write!(formatter, " s[{src0}:{}], s{src1}", u16::from(src0) + 1)
            }
            Self::ScalarBitTest { src0, src1, .. } => write!(formatter, " s{src0}, s{src1}"),
            Self::ScalarImmediate { dst, simm16, .. } => {
                write!(formatter, " s{dst}, {simm16:#x}")
            }
            Self::ScalarImmediateCompare { src, simm16, .. } => {
                write!(formatter, " s{src}, {simm16:#x}")
            }
            Self::VectorCompare { op, src0, src1 } if op.semantics().width == 64 => {
                formatter.write_str(" vcc_lo, ")?;
                match src0 {
                    VectorSource::Register(base) => {
                        write!(formatter, "v[{base}:{}]", u16::from(base) + 1)?;
                    }
                    VectorSource::Scalar(base) => {
                        write!(formatter, "s[{base}:{}]", u16::from(base) + 1)?;
                    }
                    VectorSource::Immediate(bits) => write!(formatter, "{}", bits as i32)?,
                    // The supported gfx1030 decoder refuses VOPC DPP forms.
                    VectorSource::Dpp(source) => write!(formatter, "{source}")?,
                }
                write!(formatter, ", v[{src1}:{}]", u16::from(src1) + 1)
            }
            Self::VectorCompare { src0, src1, .. } => {
                write!(formatter, " vcc_lo, {src0}, v{src1}")
            }
            Self::VectorCompareVop3 {
                sdst,
                src0,
                src1,
                abs,
                neg,
                ..
            } => {
                let source = |register: u8, bit: u8| {
                    let abs = abs & (1 << bit) != 0;
                    let neg = neg & (1 << bit) != 0;
                    match (neg, abs) {
                        (false, false) => format!("v{register}"),
                        (true, false) => format!("-v{register}"),
                        (false, true) => format!("|v{register}|"),
                        (true, true) => format!("-|v{register}|"),
                    }
                };
                write!(
                    formatter,
                    " {}, {}, {}",
                    ScalarDestination(sdst),
                    source(src0, 0),
                    source(src1, 1)
                )
            }
            Self::VectorCompareVop3Pair {
                sdst, src0, src1, ..
            } => {
                write!(
                    formatter,
                    " {}, v[{}:{}], v[{}:{}]",
                    ScalarDestination(sdst),
                    src0,
                    u16::from(src0) + 1,
                    src1,
                    u16::from(src1) + 1
                )
            }
            Self::VectorF16AluVop3 {
                op,
                dst,
                src0,
                src1,
            } => {
                // The decoder swaps the sources of the reversed form so the
                // lifting has one operand order; the assembly keeps the
                // encoded order.
                if op == VectorF16Vop3Op::SubrevF16 {
                    write!(formatter, " v{dst}, {src1}, {src0}")
                } else {
                    write!(formatter, " v{dst}, {src0}, {src1}")
                }
            }
            Self::VectorF16TernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                ..
            } => write!(formatter, " v{dst}, {src0}, {src1}, {src2}"),
            Self::VectorPackF16Vop3 {
                dst, src0, src1, ..
            } => write!(formatter, " v{dst}, {src0}, {src1}"),
            Self::VectorLdexpF16Vop3 {
                dst, src0, src1, ..
            } => write!(formatter, " v{dst}, {src0}, {src1}"),
            Self::VectorFloatAluVop3 {
                dst,
                src0,
                src1,
                abs,
                neg,
                ..
            } => {
                let source = |source: VectorSource, bit: u8| {
                    let base = source.to_string();
                    let abs = abs & (1 << bit) != 0;
                    let neg = neg & (1 << bit) != 0;
                    match (neg, abs) {
                        (false, false) => base,
                        (true, false) => format!("-{base}"),
                        (false, true) => format!("|{base}|"),
                        (true, true) => format!("-|{base}|"),
                    }
                };
                write!(
                    formatter,
                    " v{dst}, {}, {}",
                    source(src0, 0),
                    source(src1, 1)
                )
            }
            Self::VectorTernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                abs,
                neg,
                ..
            } => {
                let source = |source: VectorSource, bit: u8| {
                    let base = source.to_string();
                    let abs = abs & (1 << bit) != 0;
                    let neg = neg & (1 << bit) != 0;
                    match (neg, abs) {
                        (false, false) => base,
                        (true, false) => format!("-{base}"),
                        (false, true) => format!("|{base}|"),
                        (true, true) => format!("-|{base}|"),
                    }
                };
                write!(
                    formatter,
                    " v{dst}, {}, {}, {}",
                    source(src0, 0),
                    source(src1, 1),
                    source(src2, 2)
                )
            }
            Self::VectorPackedVop3 {
                dst,
                src0,
                src1,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}")?;
                write_packed_modifiers(formatter, select, 0, 0, 2)
            }
            Self::VectorPackedMadVop3 {
                dst,
                src0,
                src1,
                src2,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}")?;
                write_packed_modifiers(formatter, select, 0, 0, 3)
            }
            Self::VectorPackedDotVop3 {
                dst,
                src0,
                src1,
                src2,
                ..
            } => write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}"),
            Self::VectorPackedFloatVop3 {
                dst,
                src0,
                src1,
                low_neg,
                high_neg,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}")?;
                write_packed_modifiers(formatter, select, low_neg, high_neg, 2)
            }
            Self::VectorPackedFloatTernaryVop3 {
                dst,
                src0,
                src1,
                src2,
                low_neg,
                high_neg,
                select,
                ..
            } => {
                write!(formatter, " v{dst}, v{src0}, v{src1}, v{src2}")?;
                write_packed_modifiers(formatter, select, low_neg, high_neg, 3)
            }
            Self::VectorAlu {
                op,
                dst,
                src0,
                src1,
            } => {
                write!(formatter, " v{dst}, ")?;
                if op.writes_vcc() {
                    write!(formatter, "vcc_lo, ")?;
                }
                match src0 {
                    VectorSource::Dpp(source) => {
                        write!(formatter, "v{}, v{src1}", source.register)?
                    }
                    _ => write!(formatter, "{src0}, v{src1}")?,
                }
                if op.reads_vcc() {
                    write!(formatter, ", vcc_lo")?;
                }
                if let VectorSource::Dpp(source) = src0 {
                    source.fmt_modifiers(formatter)?;
                }
                Ok(())
            }
            Self::Branch { target }
            | Self::BranchSccZero { target }
            | Self::BranchSccNonzero { target }
            | Self::BranchExecZero { target }
            | Self::BranchExecNonzero { target }
            | Self::BranchVccZero { target }
            | Self::BranchVccNonzero { target } => {
                write!(formatter, " -> 0x{target:04x}")
            }
            Self::Export {
                target,
                sources: [a, b, c, d],
            } => {
                let (name, flags) = match target {
                    ExportTarget::Position0 => ("pos0", " done"),
                    ExportTarget::Parameter(index) => {
                        return write!(formatter, " param{index}, v{a}, v{b}, v{c}, v{d}");
                    }
                    ExportTarget::RenderTarget { index, done } => {
                        let done = if done { " done" } else { "" };
                        return write!(formatter, " mrt{index}, v{a}, v{b}, v{c}, v{d}{done} vm");
                    }
                    ExportTarget::Depth { done } => {
                        let done = if done { " done" } else { "" };
                        return write!(formatter, " mrtz, v{a}, v{b}, v{c}, v{d}{done} vm");
                    }
                };
                write!(formatter, " {name}, v{a}, v{b}, v{c}, v{d}{flags}")
            }
            Self::Interpolate {
                dst,
                coordinate,
                attribute,
                component,
                ..
            } => {
                let channel = ["x", "y", "z", "w"]
                    .get(usize::from(component))
                    .ok_or(fmt::Error)?;
                write!(
                    formatter,
                    " v{dst}, v{coordinate}, attr{attribute}.{channel}"
                )
            }
            Self::ImageLoad {
                dst,
                coord,
                resource,
                dmask,
                ..
            }
            | Self::ImageLoadMip {
                dst,
                coord,
                resource,
                dmask,
            } => {
                let components = dmask.count_ones() as usize;
                let destination = if components == 1 {
                    format!("v{dst}")
                } else {
                    format!("v[{dst}:{}]", usize::from(dst) + components - 1)
                };
                let last_coord = coord
                    + if matches!(self, Self::ImageLoadMip { .. }) {
                        2
                    } else {
                        1
                    };
                let last_res = resource + 7;
                write!(
                    formatter,
                    " {destination}, v[{coord}:{last_coord}], s[{resource}:{last_res}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D unorm"
                )
            }
            Self::ImageStore {
                data,
                coord,
                resource,
                dmask,
            }
            | Self::ImageStoreMip {
                data,
                coord,
                resource,
                dmask,
            } => {
                let components = dmask.count_ones() as usize;
                let source = if components == 1 {
                    format!("v{data}")
                } else {
                    format!("v[{data}:{}]", usize::from(data) + components - 1)
                };
                let last_coord = coord
                    + if matches!(self, Self::ImageStoreMip { .. }) {
                        2
                    } else {
                        1
                    };
                let last_res = resource + 7;
                write!(
                    formatter,
                    " {source}, v[{coord}:{last_coord}], s[{resource}:{last_res}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D unorm"
                )
            }
            Self::ImageGetResInfo {
                dst,
                coord,
                resource,
                dmask,
            } => {
                let last = usize::from(dst) + 3;
                let last_res = resource + 7;
                write!(
                    formatter,
                    " v[{dst}:{last}], v{coord}, s[{resource}:{last_res}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D unorm"
                )
            }
            Self::ImageSampleLz {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageSampleL {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageSampleB {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageSampleD {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            }
            | Self::ImageGather4 {
                dst,
                coord,
                resource,
                sampler,
                dmask,
            } => {
                let gather4 = matches!(self, Self::ImageGather4 { .. });
                let components = if gather4 {
                    4
                } else {
                    dmask.count_ones() as usize
                };
                let destination = if components == 1 {
                    format!("v{dst}")
                } else {
                    format!("v[{dst}:{}]", usize::from(dst) + components - 1)
                };
                let last_coord = coord
                    + if matches!(self, Self::ImageSampleD { .. }) {
                        5
                    } else if matches!(self, Self::ImageSampleL { .. } | Self::ImageSampleB { .. })
                    {
                        2
                    } else {
                        1
                    };
                let last_res = resource + 7;
                let last_samp = sampler + 3;
                write!(
                    formatter,
                    " {destination}, v[{coord}:{last_coord}], s[{resource}:{last_res}], s[{sampler}:{last_samp}] dmask:0x{dmask:x} dim:SQ_RSRC_IMG_2D"
                )
            }
            Self::ScalarNop { cycles } => write!(formatter, " {cycles}"),
            Self::InstructionPrefetch { hint } => write!(formatter, " {hint:#x}"),
            Self::VectorNop | Self::EndProgram => Ok(()),
        }
    }
}

