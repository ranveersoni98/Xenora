// SPDX-License-Identifier: GPL-3.0-or-later

//! Bounded RFC 1950 (zlib) decompressor backed by the system libz.
//!
//! Header validation (FCHECK, compression method, window size, and preset
//! dictionary absence) runs before libz is invoked, preserving the exact
//! error variants of the previous hand-rolled decoder. libz itself
//! (windowBits +15) performs DEFLATE decoding and the Adler-32 check; its
//! status, consumed-input count, and produced-output count are then mapped
//! back onto those same variants in the original precedence order:
//! output limit, exact size, trailing bytes, checksum.

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::fmt;
use std::ptr;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ZlibError {
    Truncated,
    InvalidHeader,
    UnsupportedPresetDictionary,
    InvalidBlock,
    OutputExceedsLimit,
    OutputSizeMismatch,
    ChecksumMismatch,
    TrailingBytes,
}

impl fmt::Display for ZlibError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "zlib stream is truncated"),
            Self::InvalidHeader => write!(f, "invalid zlib header"),
            Self::UnsupportedPresetDictionary => write!(f, "zlib preset dictionary is unsupported"),
            Self::InvalidBlock => write!(f, "invalid DEFLATE block"),
            Self::OutputExceedsLimit => write!(f, "decompressed size exceeds limit"),
            Self::OutputSizeMismatch => write!(f, "decompressed size does not match declared size"),
            Self::ChecksumMismatch => write!(f, "zlib Adler-32 checksum mismatch"),
            Self::TrailingBytes => write!(f, "unexpected trailing bytes after zlib stream"),
        }
    }
}

// Native macOS SDK <zlib.h>, mirroring crates/streaming/src/decode.rs. The C
// stream stays at a fixed address from inflateInit2_ through inflateEnd, and
// the buffers outlive both calls.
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
const Z_NEEDDICT: c_int = 2;
const Z_DATA_ERROR: c_int = -3;
const Z_BUF_ERROR: c_int = -5;
const Z_FINISH: c_int = 4;
const MAX_WINDOW_BITS: c_int = 15;

struct InflateOutcome {
    status: c_int,
    total_out: usize,
    avail_in: usize,
    incorrect_data_check: bool,
    ended_ok: bool,
}

/// Run one bounded `Z_FINISH` inflate over the whole input into `output`.
/// Returns `None` when the buffers cannot be described to libz or the
/// stream cannot be initialized.
fn inflate_once(input: &[u8], output: &mut [u8], window_bits: c_int) -> Option<InflateOutcome> {
    let (Ok(avail_in), Ok(avail_out)) = (
        c_uint::try_from(input.len()),
        c_uint::try_from(output.len()),
    ) else {
        return None;
    };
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
    // SAFETY: ZStream has the macOS SDK C layout. zlibVersion returns the
    // loaded library's version string. Null allocator callbacks select zlib's
    // default allocator. The input/output pointers cover avail_in/avail_out.
    let initialized = unsafe {
        inflateInit2_(
            &mut stream,
            window_bits,
            zlibVersion(),
            size_of::<ZStream>() as c_int,
        )
    };
    if initialized != Z_OK {
        return None;
    }
    // SAFETY: a successful initialization owns the stream state. The bounded,
    // nonoverlapping buffers remain valid throughout the single finish call.
    let status = unsafe { zlib_inflate(&mut stream, Z_FINISH) };
    // libz reports an Adler-32 mismatch as Z_DATA_ERROR with this message,
    // after consuming the four trailer bytes (avail_in then counts only any
    // trailing garbage). It is the only way to tell a checksum failure from
    // a malformed DEFLATE block, which share the same status code.
    // SAFETY: libz sets msg to a static NUL-terminated string or null.
    let incorrect_data_check = !stream.msg.is_null()
        && unsafe { CStr::from_ptr(stream.msg) }.to_bytes() == b"incorrect data check";
    let total_out = usize::try_from(stream.total_out).unwrap_or(usize::MAX);
    let avail_in = usize::try_from(stream.avail_in).unwrap_or(usize::MAX);
    // SAFETY: every successfully initialized stream is ended exactly once,
    // including malformed and oversized streams.
    let ended_ok = unsafe { inflateEnd(&mut stream) } == Z_OK;
    Some(InflateOutcome {
        status,
        total_out,
        avail_in,
        incorrect_data_check,
        ended_ok,
    })
}

/// Whether the DEFLATE body (everything after the two header bytes) reaches
/// a clean final block end. Only used to classify a `Z_BUF_ERROR` from the
/// wrapper inflate: libz reports both a body cut short and a body followed
/// by a truncated Adler-32 trailer the same way, but the hand-rolled
/// decoder answered `Truncated` for the former and (in exact mode) the
/// size mismatch for the latter, because the size check ran before the
/// trailer-length check.
fn deflate_ended_cleanly(input: &[u8], cap: usize) -> bool {
    let Some(body) = input.get(2..) else {
        return false;
    };
    let Some(buf_len) = cap.checked_add(1) else {
        return false;
    };
    let mut scratch = vec![0u8; buf_len];
    matches!(
        inflate_once(body, &mut scratch, -MAX_WINDOW_BITS),
        Some(outcome) if outcome.status == Z_STREAM_END
    )
}

#[cfg(test)]
fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

/// Decompress a bounded RFC 1950 zlib stream, verifying its exact expected
/// decompressed byte count (`expected_len`), `max_len` cap, and Adler-32.
pub fn decompress_zlib_exact(
    input: &[u8],
    expected_len: usize,
    max_len: usize,
) -> Result<Vec<u8>, ZlibError> {
    decompress_zlib_inner(input, expected_len, max_len, true)
}

/// Decompress a bounded RFC 1950 zlib stream whose output may end short
/// of `max_len`: a stream that reaches its end (verified Adler-32
/// included) with at most `max_len` bytes written is a success, and the
/// returned vector holds exactly the bytes written. Producing more than
/// `max_len` bytes is `OutputExceedsLimit`.
pub fn decompress_zlib_at_most(input: &[u8], max_len: usize) -> Result<Vec<u8>, ZlibError> {
    decompress_zlib_inner(input, max_len, max_len, false)
}

fn decompress_zlib_inner(
    input: &[u8],
    expected_len: usize,
    max_len: usize,
    exact: bool,
) -> Result<Vec<u8>, ZlibError> {
    if expected_len > max_len {
        return Err(ZlibError::OutputExceedsLimit);
    }
    if input.len() < 6 {
        return Err(ZlibError::Truncated);
    }
    let cmf = input[0];
    let flg = input[1];
    if (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return Err(ZlibError::InvalidHeader);
    }
    if cmf & 0x0f != 8 || (cmf >> 4) > 7 {
        return Err(ZlibError::InvalidHeader);
    }
    if flg & 0x20 != 0 {
        return Err(ZlibError::UnsupportedPresetDictionary);
    }

    // `expected_len` is the output cap in both modes (the exact-mode
    // expectation equals the cap). The buffer carries one overflow byte so
    // a stream producing cap+1 bytes is distinguishable from one producing
    // exactly cap, mirroring the streaming crate's inflate wrapper.
    let cap = expected_len;
    let Some(buf_len) = cap.checked_add(1) else {
        return Err(ZlibError::OutputExceedsLimit);
    };
    if c_uint::try_from(buf_len).is_err() {
        return Err(ZlibError::OutputExceedsLimit);
    }
    let mut out = vec![0u8; buf_len];
    let Some(outcome) = inflate_once(input, &mut out, MAX_WINDOW_BITS) else {
        return Err(ZlibError::InvalidBlock);
    };
    let produced = outcome.total_out;

    match outcome.status {
        Z_STREAM_END => {
            if !outcome.ended_ok {
                return Err(ZlibError::InvalidBlock);
            }
            if produced > cap {
                return Err(ZlibError::OutputExceedsLimit);
            }
            if exact && produced != expected_len {
                return Err(ZlibError::OutputSizeMismatch);
            }
            if outcome.avail_in > 0 {
                return Err(ZlibError::TrailingBytes);
            }
            out.truncate(produced);
            Ok(out)
        }
        Z_DATA_ERROR if outcome.incorrect_data_check => {
            // libz consumed the Adler-32 trailer and failed the comparison;
            // avail_in counts only bytes after it. Preserve the hand-rolled
            // precedence: limit, then size, then trailing, then checksum.
            if produced > cap {
                return Err(ZlibError::OutputExceedsLimit);
            }
            if exact && produced != expected_len {
                return Err(ZlibError::OutputSizeMismatch);
            }
            if outcome.avail_in > 0 {
                return Err(ZlibError::TrailingBytes);
            }
            Err(ZlibError::ChecksumMismatch)
        }
        Z_DATA_ERROR => {
            if produced > cap {
                return Err(ZlibError::OutputExceedsLimit);
            }
            Err(ZlibError::InvalidBlock)
        }
        Z_NEEDDICT => Err(ZlibError::UnsupportedPresetDictionary),
        Z_BUF_ERROR => {
            // With Z_FINISH this is input exhausted before stream end, or
            // the output buffer (cap+overflow byte) filled first.
            if produced > cap {
                return Err(ZlibError::OutputExceedsLimit);
            }
            if exact && produced != expected_len && deflate_ended_cleanly(input, cap) {
                return Err(ZlibError::OutputSizeMismatch);
            }
            Err(ZlibError::Truncated)
        }
        _ => {
            if produced > cap {
                return Err(ZlibError::OutputExceedsLimit);
            }
            Err(ZlibError::InvalidBlock)
        }
    }
}

/// Encode `data` into a valid RFC 1950 zlib stream using stored DEFLATE blocks.
#[cfg(test)]
pub fn compress_zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01]; // CM=8, CINFO=7, FCHECK=1
    let mut offset = 0;
    loop {
        let remaining = data.len() - offset;
        let chunk_len = remaining.min(65535);
        let is_final = offset + chunk_len == data.len();
        out.push(u8::from(is_final)); // BFINAL | BTYPE=00
        let len16 = chunk_len as u16;
        out.extend_from_slice(&len16.to_le_bytes());
        out.extend_from_slice(&(!len16).to_le_bytes());
        out.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
        if is_final {
            break;
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn decompresses_independent_fixed_huffman_vector() {
        // Independently compressed with standard zlib Z_FIXED (BTYPE=1).
        let compressed = decode_hex("78018b08320a666480001630d9b81f0018020275");
        assert_eq!((compressed[2] >> 1) & 3, 1);
        let expected = b"XR2S\x01\x00\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x00\x00\x81\xbf";
        let out = decompress_zlib_exact(&compressed, expected.len(), 1024).unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn decompresses_independent_dynamic_huffman_vector() {
        // Independently compressed with standard zlib Z_HUFFMAN_ONLY (BTYPE=2).
        let compressed = decode_hex(
            "780105c1037220000000b1dabadabeda7627fbff4735010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa81c1a1e191d1b1f189c9a9e999d9b9f9857f8b4bcb2bab6beb1b9b5bdb3bbb7bfb078747c7ff4f4ecfce2f2eafae6f6eefee1f1e9f9e5f5edfde3f3ebfbe7f7eff0005f5ba65",
        );
        assert_eq!((compressed[2] >> 1) & 3, 2);
        let mut expected = Vec::with_capacity(764);
        expected.extend(std::iter::repeat_n(b'A', 500));
        expected.extend(std::iter::repeat_n(b'B', 200));
        expected.extend(0u8..64);
        let out = decompress_zlib_exact(&compressed, expected.len(), 4096).unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn rejects_corrupt_headers_limits_checksums_and_trailing_bytes() {
        let compressed = decode_hex("78018b08320a666480001630d9b81f0018020275");
        assert_eq!(
            decompress_zlib_exact(&compressed, 20, 16),
            Err(ZlibError::OutputExceedsLimit)
        );
        assert_eq!(
            decompress_zlib_exact(&compressed, 21, 1024),
            Err(ZlibError::OutputSizeMismatch)
        );
        assert_eq!(
            decompress_zlib_exact(&compressed[..compressed.len() - 1], 20, 1024),
            Err(ZlibError::Truncated)
        );
        let mut bad_hdr = compressed.clone();
        bad_hdr[1] ^= 1;
        assert_eq!(
            decompress_zlib_exact(&bad_hdr, 20, 1024),
            Err(ZlibError::InvalidHeader)
        );
        let mut bad_crc = compressed.clone();
        *bad_crc.last_mut().unwrap() ^= 1;
        assert_eq!(
            decompress_zlib_exact(&bad_crc, 20, 1024),
            Err(ZlibError::ChecksumMismatch)
        );
        let mut trailing = compressed;
        trailing.push(0);
        assert_eq!(
            decompress_zlib_exact(&trailing, 20, 1024),
            Err(ZlibError::TrailingBytes)
        );
    }

    #[test]
    fn rejects_preset_dictionary_oversized_window_and_cut_body() {
        let compressed = decode_hex("78018b08320a666480001630d9b81f0018020275");
        // FDICT set with a valid FCHECK (0x78 0x20): preset dictionaries are
        // unsupported, in both modes.
        let mut fdict = compressed.clone();
        fdict[1] = 0x20;
        assert_eq!(
            decompress_zlib_exact(&fdict, 20, 1024),
            Err(ZlibError::UnsupportedPresetDictionary)
        );
        assert_eq!(
            decompress_zlib_at_most(&fdict, 1024),
            Err(ZlibError::UnsupportedPresetDictionary)
        );
        // CINFO=8 (window > 32 KiB) with a valid FCHECK (0x88 0x1c).
        let mut wide_window = compressed.clone();
        wide_window[0] = 0x88;
        wide_window[1] = 0x1c;
        assert_eq!(
            decompress_zlib_exact(&wide_window, 20, 1024),
            Err(ZlibError::InvalidHeader)
        );
        // Body cut short, and a header-only fragment.
        assert_eq!(
            decompress_zlib_exact(&compressed[..10], 20, 1024),
            Err(ZlibError::Truncated)
        );
        assert_eq!(
            decompress_zlib_at_most(&compressed[..2], 1024),
            Err(ZlibError::Truncated)
        );
        // Reserved block type (BTYPE=3) after a valid header.
        let mut bad_block = vec![0x78, 0x01, 0x07, 0, 0, 0, 0];
        bad_block.extend_from_slice(&[0, 0, 0, 1]);
        assert_eq!(
            decompress_zlib_exact(&bad_block, 0, 1024),
            Err(ZlibError::InvalidBlock)
        );
        // A bad Adler-32 in at-most mode is still a checksum failure, not
        // the short-stream success.
        let mut bad_crc = compressed.clone();
        *bad_crc.last_mut().unwrap() ^= 1;
        assert_eq!(
            decompress_zlib_at_most(&bad_crc, 1024),
            Err(ZlibError::ChecksumMismatch)
        );
        // Combined faults keep the hand-rolled precedence: the exact-size
        // check runs before trailer-length and checksum checks, and
        // trailing bytes are reported before a checksum mismatch.
        assert_eq!(
            decompress_zlib_exact(&compressed[..compressed.len() - 1], 21, 1024),
            Err(ZlibError::OutputSizeMismatch)
        );
        assert_eq!(
            decompress_zlib_exact(&bad_crc, 21, 1024),
            Err(ZlibError::OutputSizeMismatch)
        );
        let mut bad_crc_trailing = bad_crc.clone();
        bad_crc_trailing.push(0);
        assert_eq!(
            decompress_zlib_exact(&bad_crc_trailing, 20, 1024),
            Err(ZlibError::TrailingBytes)
        );
    }

    #[test]
    fn short_stream_is_success_at_most_but_mismatch_exact() {
        let packed = compress_zlib_stored(b"abc");
        // StreamEnd with fewer bytes than the allowance: success, and
        // the tail is simply not produced.
        assert_eq!(decompress_zlib_at_most(&packed, 16).unwrap(), b"abc");
        assert_eq!(
            decompress_zlib_exact(&packed, 16, 1024),
            Err(ZlibError::OutputSizeMismatch)
        );
        // More bytes than the allowance is still a limit failure.
        assert_eq!(
            decompress_zlib_at_most(&packed, 2),
            Err(ZlibError::OutputExceedsLimit)
        );
        // An empty stream at a zero allowance is a success.
        let empty = compress_zlib_stored(b"");
        assert_eq!(decompress_zlib_at_most(&empty, 0).unwrap(), b"");
    }
}
