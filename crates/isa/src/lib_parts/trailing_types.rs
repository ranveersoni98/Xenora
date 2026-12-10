/// Bitwise operation that atomically updates a Local Data Share dword.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareBitwiseOp {
    /// AND with the input word.
    And,
    /// OR with the input word.
    Or,
    /// XOR with the input word.
    Xor,
}

/// Comparison used by an LDS dword minimum or maximum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareMinMaxOp {
    /// Signed minimum.
    MinI32,
    /// Signed maximum.
    MaxI32,
    /// Unsigned minimum.
    MinU32,
    /// Unsigned maximum.
    MaxU32,
}

/// Update applied by an unsigned LDS dword arithmetic atomic.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareArithmeticOp {
    /// Subtract the source from the stored word modulo 2^32.
    Sub,
    /// Subtract the stored word from the source modulo 2^32.
    Rsub,
    /// Increment up to the source bound, with wrap to zero.
    Inc,
    /// Decrement, with wrap or reset to the source bound.
    Dec,
}

/// Update applied by an LDS dword exchange or conditional update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareExchangeOp {
    /// Clear the bits in DATA0, then OR DATA1 into the word.
    MaskedOr,
    /// Replace the word with DATA1 if the word equals DATA0.
    CompareStore,
    /// Replace the word with DATA1 on binary32 ordered equality with DATA0.
    CompareStoreF32,
    /// Unconditionally replace the word with DATA0.
    Exchange,
}

/// Width of a contiguous multi-dword LDS transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareWideWidth {
    B64,
    B96,
    B128,
}

impl DataShareWideWidth {
    pub const fn dwords(self) -> u8 {
        match self {
            Self::B64 => 2,
            Self::B96 => 3,
            Self::B128 => 4,
        }
    }
}

/// Scaling of each immediate in the indexed DS pair instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataSharePairStride {
    Dword,
    St64,
}

impl DataSharePairStride {
    /// Convert one unsigned immediate to a byte offset (RDNA 2 ISA §10.4.3).
    pub const fn byte_offset(self, offset: u8) -> u16 {
        let step = match self {
            Self::Dword => 4,
            Self::St64 => 256,
        };
        offset as u16 * step
    }

    /// A qword has twice the byte width of a dword. Use a wide result for ST64.
    pub const fn qword_byte_offset(self, offset: u8) -> u32 {
        self.byte_offset(offset) as u32 * 2
    }
}

/// Width of a narrow DS (data share / LDS) write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareWriteWidth {
    /// 8-bit byte store.
    Byte,
    /// 16-bit halfword store.
    Halfword,
}

/// Width and sign-extension behavior of a narrow DS (data share / LDS) read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareReadWidth {
    /// Unsigned 8-bit read, zero-extended to 32 bits.
    U8,
    /// Signed 8-bit read, sign-extended to 32 bits.
    I8,
    /// Unsigned 16-bit read, zero-extended to 32 bits.
    U16,
    /// Signed 16-bit read, sign-extended to 32 bits.
    I16,
}

/// Component count of a supported non-D16 MTBUF typed-buffer access.
///
/// AMD RDNA 2 ISA guide §12.15 and §13.6.1. The bounded decoder does not yet
/// accept the XYZ form; this enum is the x, xy and xyzw subset claimed for the
/// first typed-buffer batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypedBufferWidth {
    /// One 32-bit register component.
    X,
    /// Two consecutive 32-bit register components.
    XY,
    /// Four consecutive 32-bit register components.
    XYZW,
}

impl TypedBufferWidth {
    /// Number of 32-bit register components transferred by the instruction.
    pub const fn components(self) -> u8 {
        match self {
            Self::X => 1,
            Self::XY => 2,
            Self::XYZW => 4,
        }
    }

    /// Payload size in bytes for the tightly packed 32-bit formats in the
    /// initial typed-buffer subset.
    pub const fn payload_bytes(self) -> u8 {
        self.components() * 4
    }
}

/// A supported 32-bit typed-buffer memory format (AMD RDNA 2 ISA guide §8.2.8
/// Table 47). FLOAT, UINT and SINT are bit-preserving for non-D16 32-bit
/// memory elements; the distinction is still validated because it is part of
/// the instruction contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypedBufferFormat {
    /// `BUF_FMT_32_UINT` (format 20).
    Uint32,
    /// `BUF_FMT_32_SINT` (format 21).
    Sint32,
    /// `BUF_FMT_32_FLOAT` (format 22).
    Float32,
    /// `BUF_FMT_32_32_UINT` (format 62).
    Uint32x2,
    /// `BUF_FMT_32_32_SINT` (format 63).
    Sint32x2,
    /// `BUF_FMT_32_32_FLOAT` (format 64).
    Float32x2,
    /// `BUF_FMT_32_32_32_32_UINT` (format 75).
    Uint32x4,
    /// `BUF_FMT_32_32_32_32_SINT` (format 76).
    Sint32x4,
    /// `BUF_FMT_32_32_32_32_FLOAT` (format 77).
    Float32x4,
}

impl TypedBufferFormat {
    /// Decode the seven-bit MTBUF FORMAT field for the supported 32-bit subset.
    pub const fn from_field(field: u8) -> Option<Self> {
        match field {
            20 => Some(Self::Uint32),
            21 => Some(Self::Sint32),
            22 => Some(Self::Float32),
            62 => Some(Self::Uint32x2),
            63 => Some(Self::Sint32x2),
            64 => Some(Self::Float32x2),
            75 => Some(Self::Uint32x4),
            76 => Some(Self::Sint32x4),
            77 => Some(Self::Float32x4),
            _ => None,
        }
    }

    /// Number of memory components in the format.
    pub const fn components(self) -> u8 {
        match self {
            Self::Uint32 | Self::Sint32 | Self::Float32 => 1,
            Self::Uint32x2 | Self::Sint32x2 | Self::Float32x2 => 2,
            Self::Uint32x4 | Self::Sint32x4 | Self::Float32x4 => 4,
        }
    }

    /// LLVM/AMD buffer-format name.
    pub const fn llvm_name(self) -> &'static str {
        match self {
            Self::Uint32 => "BUF_FMT_32_UINT",
            Self::Sint32 => "BUF_FMT_32_SINT",
            Self::Float32 => "BUF_FMT_32_FLOAT",
            Self::Uint32x2 => "BUF_FMT_32_32_UINT",
            Self::Sint32x2 => "BUF_FMT_32_32_SINT",
            Self::Float32x2 => "BUF_FMT_32_32_FLOAT",
            Self::Uint32x4 => "BUF_FMT_32_32_32_32_UINT",
            Self::Sint32x4 => "BUF_FMT_32_32_32_32_SINT",
            Self::Float32x4 => "BUF_FMT_32_32_32_32_FLOAT",
        }
    }
}

/// Width and extension behavior of an LDS read into a 16-bit register half.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataShareD16ReadWidth {
    /// Unsigned 8-bit read, zero-extended to 16 bits.
    U8,
    /// Signed 8-bit read, sign-extended to 16 bits.
    I8,
    /// Unsigned 16-bit read.
    U16,
}

impl From<DataShareD16ReadWidth> for DataShareReadWidth {
    fn from(width: DataShareD16ReadWidth) -> Self {
        match width {
            DataShareD16ReadWidth::U8 => Self::U8,
            DataShareD16ReadWidth::I8 => Self::I8,
            DataShareD16ReadWidth::U16 => Self::U16,
        }
    }
}

/// Width and extension behavior of a MUBUF load in the narrowed synthetic ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferLoadWidth {
    /// Low byte, zero-extended into the destination dword.
    U8,
    /// Low byte, sign-extended into the destination dword.
    S8,
    /// Low halfword, zero-extended into the destination dword.
    U16,
    /// Low halfword, sign-extended into the destination dword.
    S16,
    /// Whole dword.
    Dword,
    /// Two consecutive dwords into consecutive VGPRs.
    Dwordx2,
    /// Four consecutive dwords into consecutive VGPRs.
    Dwordx4,
}

/// Width of a MUBUF store in the narrowed synthetic ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferStoreWidth {
    /// Replace only the low byte of the lane output word.
    Byte,
    /// Replace only the low halfword of the lane output word.
    Short,
    /// Replace the whole lane output word.
    Dword,
    /// Replace two consecutive lane output words.
    Dwordx2,
    /// Replace four consecutive lane output words.
    Dwordx4,
}

