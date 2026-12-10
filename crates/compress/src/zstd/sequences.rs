// SPDX-License-Identifier: GPL-3.0-or-later

use super::Result;
use super::bits::BackwardBits;
use super::fse::FseTable;

pub(crate) const LL_BASE: [u32; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 32, 40, 48, 64,
    128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];
pub(crate) const LL_BITS: [u8; 36] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11,
    12, 13, 14, 15, 16,
];
pub(crate) const ML_BASE: [u32; 53] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027,
    2051, 4099, 8195, 16387, 32771, 65539,
];
pub(crate) const ML_BITS: [u8; 53] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
];

#[derive(Clone)]
pub(crate) enum SymbolTable {
    Fse(FseTable),
    Rle(u8),
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SymbolMode {
    Predefined,
    Rle,
    FseCompressed,
    Repeat,
}

impl SymbolTable {
    pub(crate) fn initial_state(&self, bits: &mut BackwardBits<'_>) -> Result<usize> {
        match self {
            Self::Fse(table) => table.initial(bits),
            Self::Rle(_) => Ok(0),
        }
    }

    pub(crate) fn symbol(&self, state: usize) -> u8 {
        match self {
            Self::Fse(table) => table.symbol(state),
            Self::Rle(symbol) => *symbol,
        }
    }

    pub(crate) fn update(&self, state: usize, bits: &mut BackwardBits<'_>) -> Result<usize> {
        match self {
            Self::Fse(table) => table.update(state, bits),
            Self::Rle(_) => Ok(0),
        }
    }
}
