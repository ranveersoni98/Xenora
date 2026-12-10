// SPDX-License-Identifier: LGPL-2.1-or-later
//! Fallible vector workspace helpers retained with the vendored LZMS codec.

use std::collections::TryReserveError;
use std::vec::Vec;

pub(crate) fn filled_vec<T: Clone>(size: usize, value: T) -> Result<Vec<T>, TryReserveError> {
    let mut values = Vec::new();
    values.try_reserve_exact(size)?;
    values.resize(size, value);
    Ok(values)
}

pub(crate) fn ensure_capacity<T>(values: &Vec<T>, additional: usize) -> Result<(), ()> {
    if additional <= values.capacity() - values.len() {
        Ok(())
    } else {
        Err(())
    }
}

pub(crate) fn resize_within_capacity<T: Clone>(
    values: &mut Vec<T>,
    size: usize,
    value: T,
) -> Result<(), ()> {
    if size > values.capacity() {
        return Err(());
    }
    values.resize(size, value);
    Ok(())
}
