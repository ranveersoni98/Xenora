// A separate address proof uses the first and last of the 4096 possible
// dispatch indices. For a nonnegative affine expression, checked addition
// and constant scaling of both endpoints prove every intermediate lane.
#[derive(Clone, Copy)]
struct AddressRange {
    first: u32,
    last: u32,
}

impl AddressRange {
    fn constant(value: u32) -> Self {
        Self {
            first: value,
            last: value,
        }
    }

    fn add(self, other: Self) -> Option<Self> {
        Some(Self {
            first: self.first.checked_add(other.first)?,
            last: self.last.checked_add(other.last)?,
        })
    }

    fn scale(self, count: Self) -> Option<Self> {
        if count.first != count.last {
            return None;
        }
        let factor = 1_u32.checked_shl(count.first)?;
        Some(Self {
            first: self.first.checked_mul(factor)?,
            last: self.last.checked_mul(factor)?,
        })
    }
}

struct OutputProof {
    registers: [Option<AddressRange>; 256],
    written: std::collections::HashSet<u64>,
}

impl OutputProof {
    fn new() -> Self {
        let mut registers = [None; 256];
        registers[0] = Some(AddressRange {
            first: 0,
            last: (MAX_INPUT_WORDS - 1) as u32,
        });
        Self {
            registers,
            written: Default::default(),
        }
    }

    fn write(&mut self, index: u8, width: u8, offset: usize) -> Result<(), ReferenceError> {
        let range = self.registers[usize::from(index)].ok_or_else(|| {
            error(
                offset,
                "output index is not a provably affine lane expression",
            )
        })?;
        let step = u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1);
        if step < u64::from(width) {
            return Err(error(offset, "output lanes are not statically disjoint"));
        }
        for lane in 0..MAX_INPUT_WORDS as u64 {
            let start = u64::from(range.first) + step * lane;
            for component in 0..u64::from(width) {
                if !self.written.insert(start + component) {
                    return Err(error(offset, "overlapping output memory writes"));
                }
            }
        }
        Ok(())
    }

    fn write_scaled(
        &mut self,
        index: u8,
        components: u8,
        offset: usize,
    ) -> Result<(), ReferenceError> {
        let range = self.registers[usize::from(index)].ok_or_else(|| {
            error(
                offset,
                "output index is not a provably affine lane expression",
            )
        })?;
        let step = u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1)
            * u64::from(components);
        if step < u64::from(components) {
            return Err(error(offset, "output lanes are not statically disjoint"));
        }
        for lane in 0..MAX_INPUT_WORDS as u64 {
            let start = (u64::from(range.first)
                + lane * u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1))
                * u64::from(components);
            for component in 0..u64::from(components) {
                if !self.written.insert(start + component) {
                    return Err(error(offset, "overlapping output memory writes"));
                }
            }
        }
        Ok(())
    }

    fn prove_flat(
        &self,
        addr: u8,
        width: u8,
        store: bool,
        offset: usize,
    ) -> Result<(), ReferenceError> {
        let aperture = self.registers[usize::from(addr) + 1]
            .ok_or_else(|| error(offset, "flat aperture selector is not a constant"))?;
        let expected = u32::from(store);
        if aperture.first != expected || aperture.last != expected {
            return Err(error(
                offset,
                if store {
                    "flat store outside the output aperture"
                } else {
                    "flat load outside the input aperture"
                },
            ));
        }
        let range = self.registers[usize::from(addr)].ok_or_else(|| {
            error(
                offset,
                "flat address is not a provably affine lane expression",
            )
        })?;
        let width = u64::from(width) * 4;
        let start = u64::from(range.first);
        let step = u64::from(range.last - range.first) / (MAX_INPUT_WORDS as u64 - 1);
        if !start.is_multiple_of(width)
            || !step.is_multiple_of(width)
            || start + width > 16
            || step > 16
            || (store && step < width)
        {
            return Err(error(
                offset,
                "flat address is not provably aligned, in range and disjoint",
            ));
        }
        Ok(())
    }

    fn clear(&mut self, dst: u8, width: usize) {
        let start = usize::from(dst);
        self.registers[start..start + width].fill(None);
    }

    fn step(
        &mut self,
        op: Op,
        exec: u32,
        scalar: impl Fn(u8) -> Option<u32>,
        offset: usize,
    ) -> Result<(), ReferenceError> {
        if exec != u32::MAX
            && matches!(
                op,
                Op::Load { .. }
                    | Op::Store { .. }
                    | Op::TypedLoad { .. }
                    | Op::TypedStore { .. }
                    | Op::FlatLoad { .. }
                    | Op::FlatStore { .. }
                    | Op::ScratchLoad { .. }
                    | Op::ScratchStore { .. }
                    | Op::AtomicAdd { .. }
                    | Op::AtomicCmpSwap { .. }
            )
        {
            return Err(error(
                offset,
                "vector-memory operation requires statically full EXEC",
            ));
        }
        if exec == 0 {
            return Ok(());
        }
        let get = |slot: u8| self.registers[usize::from(slot)];
        let (dst, proven) = match op {
            Op::Store { index, width, .. } => {
                return self.write(index, store_dword_span(width), offset);
            }
            Op::TypedStore {
                index, components, ..
            } => {
                return self.write_scaled(index, components, offset);
            }
            Op::TypedLoad {
                data, components, ..
            } => {
                self.clear(data, usize::from(components));
                return Ok(());
            }
            Op::FlatLoad { data, addr, dwords } => {
                self.prove_flat(addr, dwords, false, offset)?;
                self.clear(data, usize::from(dwords));
                return Ok(());
            }
            Op::FlatStore { addr, dwords, .. } => {
                return self.prove_flat(addr, dwords, true, offset);
            }
            Op::ScratchLoad { data, kind, .. } => {
                self.clear(data, usize::from(kind.span()));
                return Ok(());
            }
            Op::ScratchStore { .. } => {
                return Ok(());
            }
            Op::AtomicAdd {
                data,
                index,
                returning,
                ..
            }
            | Op::AtomicCmpSwap {
                data,
                index,
                returning,
                ..
            } => {
                self.write(index, 1, offset)?;
                if returning {
                    self.clear(data, 1);
                }
                return Ok(());
            }
            Op::Load { data, width, .. } => {
                self.clear(data, usize::from(load_dword_span(width)));
                return Ok(());
            }
            Op::DataShareReadNarrow { dst, .. }
            | Op::DataShareReadD16 { dst, .. }
            | Op::DataShareRead { dst, .. }
            | Op::DataShareReadAddTid { dst, .. }
            | Op::DataSharePermute { dst, .. }
            | Op::DataShareSwizzle { dst, .. }
            | Op::DataShareAtomicAddReturn { dst, .. }
            | Op::DataShareAtomicAddF32 { dst: Some(dst), .. }
            | Op::DataShareAtomicBitwise { dst: Some(dst), .. }
            | Op::DataShareAtomicMinMax { dst: Some(dst), .. }
            | Op::DataShareAtomicArithmetic { dst: Some(dst), .. }
            | Op::DataShareAtomicExchange { dst: Some(dst), .. } => {
                self.clear(dst, 1);
                return Ok(());
            }
            Op::DataShareRead2 { dst, .. } | Op::DataShareAtomicExchange2 { dst, .. } => {
                self.clear(dst, 2);
                return Ok(());
            }
            Op::DataShareReadWide { dst, dwords, .. } => {
                self.clear(dst, usize::from(dwords));
                return Ok(());
            }
            Op::DataShareRead2Wide { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Op::ImageSample { dst, dmask, .. } | Op::ImageLoad { dst, dmask, .. } => {
                self.clear(dst, dmask.count_ones() as usize);
                return Ok(());
            }
            Op::ImageGather4 { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Op::ImageGetResInfo { dst, .. } => {
                self.clear(dst, 4);
                return Ok(());
            }
            Op::Swap(dst, src) => {
                if exec == u32::MAX {
                    self.registers.swap(usize::from(dst), usize::from(src));
                } else {
                    self.clear(dst, 1);
                    self.clear(src, 1);
                }
                return Ok(());
            }
            Op::Move(dst, Source::Immediate(bits)) => (dst, Some(AddressRange::constant(bits))),
            Op::Move(dst, Source::Register(src)) => (dst, get(src)),
            Op::MoveScalar(dst, src) => (dst, scalar(src).map(AddressRange::constant)),
            Op::Add(dst, left, right) => (dst, get(left).and_then(|left| left.add(get(right)?))),
            Op::VectorInteger(VectorInteger::Add, dst, source, right) => {
                let left = match source {
                    CompareSource::Vector(src) => get(src),
                    CompareSource::Immediate(bits) => Some(AddressRange::constant(bits)),
                    CompareSource::Scalar(src) => scalar(src).map(AddressRange::constant),
                };
                (dst, left.and_then(|left| left.add(get(right)?)))
            }
            Op::Vector(VectorAlu::ShiftLeft, dst, count, value) => {
                (dst, get(value).and_then(|value| value.scale(get(count)?)))
            }
            Op::Vector(_, dst, ..)
            | Op::VectorInteger(_, dst, ..)
            | Op::VectorIntegerTernary(_, dst, ..)
            | Op::VectorFloat(_, dst, ..)
            | Op::VectorF16(_, dst, ..)
            | Op::VectorF16Vop3(_, dst, ..)
            | Op::VectorF16TernaryVop3(_, dst, ..)
            | Op::VectorPackF16Vop3(dst, ..)
            | Op::VectorLdexpF16Vop3(dst, ..)
            | Op::VectorFloatVop3(_, dst, ..)
            | Op::VectorTernaryVop3(dst, ..)
            | Op::VectorMbcnt { dst, .. }
            | Op::Packed(_, dst, ..)
            | Op::PackedMad(_, dst, ..)
            | Op::PackedDot(_, dst, ..)
            | Op::PackedF16(_, dst, ..)
            | Op::PackedF16Fma(dst, ..)
            | Op::VectorUnary(_, dst, ..) => (dst, None),
            _ => return Ok(()),
        };
        self.registers[usize::from(dst)] = if exec == u32::MAX { proven } else { None };
        Ok(())
    }
}
