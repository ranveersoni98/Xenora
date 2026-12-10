// SPDX-License-Identifier: LGPL-2.1-or-later
//! Shared longest-common-prefix helper retained with the vendored LZMS codec.

pub(crate) fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    let mut length = 0;
    while length < left.len() && length < right.len() && left[length] == right[length] {
        length += 1;
    }
    length
}
