// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr;

// Native macOS SDK <zlib.h>. The C stream stays at a fixed address from
// inflateInit2_ through inflateEnd, and the buffers outlive both calls.
// The system library provides the RFC 1950/1951 implementation.
#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: Option<unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> *mut c_void>,
    zfree: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

#[link(name = "z")]
unsafe extern "C" {
    fn zlibVersion() -> *const c_char;
    fn inflateInit2_(
        stream: *mut ZStream,
        window_bits: c_int,
        version: *const c_char,
        size: c_int,
    ) -> c_int;
    #[link_name = "inflate"]
    fn zlib_inflate(stream: *mut ZStream, flush: c_int) -> c_int;
    fn inflateEnd(stream: *mut ZStream) -> c_int;
}

const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_FINISH: c_int = 4;
const MAX_WINDOW_BITS: c_int = 15;

// `output` contains the declared decoded length plus one overflow byte.
pub(crate) fn inflate(input: &[u8], output: &mut [u8], wrapped: bool) -> bool {
    let (Ok(avail_in), Ok(avail_out)) = (
        c_uint::try_from(input.len()),
        c_uint::try_from(output.len()),
    ) else {
        return false;
    };
    let expected = output.len() - 1;
    let mut stream = ZStream {
        next_in: input.as_ptr(),
        avail_in,
        total_in: 0,
        next_out: output.as_mut_ptr(),
        avail_out,
        total_out: 0,
        msg: ptr::null(),
        state: ptr::null_mut(),
        zalloc: None,
        zfree: None,
        opaque: ptr::null_mut(),
        data_type: 0,
        adler: 0,
        reserved: 0,
    };
    let window = if wrapped {
        MAX_WINDOW_BITS
    } else {
        -MAX_WINDOW_BITS
    };
    // SAFETY: ZStream has the macOS SDK C layout. zlibVersion returns the
    // loaded library's version string. Null allocator callbacks select zlib's
    // default allocator. The input/output pointers cover avail_in/avail_out.
    let initialized = unsafe {
        inflateInit2_(
            &mut stream,
            window,
            zlibVersion(),
            size_of::<ZStream>() as c_int,
        )
    };
    if initialized != Z_OK {
        return false;
    }
    // SAFETY: a successful initialization owns the stream state. The bounded,
    // nonoverlapping buffers remain valid throughout the single finish call.
    let status = unsafe { zlib_inflate(&mut stream, Z_FINISH) };
    let exact = status == Z_STREAM_END
        && stream.total_in == input.len() as c_ulong
        && stream.total_out == expected as c_ulong;
    // SAFETY: every successfully initialized stream is ended exactly once,
    // including malformed and oversized streams.
    let ended = unsafe { inflateEnd(&mut stream) };
    exact && ended == Z_OK
}

// An LZ4 nibble of 15 introduces a sequence of extra length bytes. A byte
// less than 255 terminates the sequence. Enforce the output budget as we read
// each byte so malformed length chains never overflow arithmetic.
fn lz4_length(input: &mut &[u8], nibble: usize, limit: usize) -> Option<usize> {
    let mut length = nibble;
    if length > limit {
        return None;
    }
    if nibble == 15 {
        loop {
            let (&extra, rest) = input.split_first()?;
            *input = rest;
            length = length.checked_add(usize::from(extra))?;
            if length > limit {
                return None;
            }
            if extra != 255 {
                break;
            }
        }
    }
    Some(length)
}

pub(crate) fn lz4(mut input: &[u8], output: &mut [u8]) -> bool {
    let mut written = 0usize;
    let mut last_match = None;
    while let Some((&token, rest)) = input.split_first() {
        input = rest;
        let Some(literals) =
            lz4_length(&mut input, usize::from(token >> 4), output.len() - written)
        else {
            return false;
        };
        let Some((literal_bytes, rest)) = input.split_at_checked(literals) else {
            return false;
        };
        input = rest;
        output[written..written + literals].copy_from_slice(literal_bytes);
        written += literals;

        if input.is_empty() {
            // The last sequence contains literals only. The block-format end
            // conditions reserve five final literal bytes, and require the
            // last match to start at least twelve bytes before the end.
            return written == output.len()
                && last_match.is_none_or(|start| literals >= 5 && written - start >= 12);
        }
        let Some((offset, rest)) = input.split_at_checked(2) else {
            return false;
        };
        input = rest;
        let distance = usize::from(u16::from_le_bytes(offset.try_into().expect("two bytes")));
        let Some(length_limit) = (output.len() - written).checked_sub(4) else {
            return false;
        };
        if distance == 0 || distance > written {
            return false;
        }
        let Some(extra) = lz4_length(&mut input, usize::from(token & 15), length_limit) else {
            return false;
        };
        let length = 4 + extra;
        last_match = Some(written);
        // The first period comes from existing history. Subsequent copies
        // use only bytes already written, preserving forward overlap semantics.
        let mut copied = distance.min(length);
        output.copy_within(written - distance..written - distance + copied, written);
        while copied < length {
            let count = copied.min(length - copied);
            output.copy_within(written..written + count, written + copied);
            copied += count;
        }
        written += length;
    }
    false
}
