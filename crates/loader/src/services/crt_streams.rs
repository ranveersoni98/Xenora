// SPDX-License-Identifier: GPL-3.0-or-later

//! The streams of a hosted C program, and where their output goes.
//!
//! `__acrt_iob_func` hands out the `FILE` objects for `stdin`, `stdout` and
//! `stderr`. What the guest writes to `stdout` and to `stderr` is kept in two
//! host-side buffers that a host or a test reads through `ServicesState`.
//!
//! The standard streams "always open in text mode by default", and in text
//! mode "each line feed is replaced with a carriage return-line feed pair"
//! that "has no effect on the return value" (Microsoft Learn, "Text and
//! binary mode file I/O" and "fwrite"). The buffers hold the bytes after that
//! replacement, which is what the operating system would be handed.
//!
//! A stream that `fopen` returned is a file on the in-memory drive; its rules
//! are in `crt_files.rs`.
//!
//! Output is never held back: there is no buffering to flush or to configure.
//! A pointer that is no stream, reading `stdin` and closing a standard stream
//! are not modelled and stop the guest with the runtime-limit fault.

use super::crt_files::{
    self, EACCES, EBADF, EEXIST, EILSEQ, EINVAL, ENOENT, ENOSPC, ERANGE, FileStreams,
};
use super::crt_format::{self, Floats, FormatError, Source};
use super::crt_scan;
use super::files::DriveEntry;
use super::{ObjectState, ServicesState};
use crate::cpu::ExitReason;
use std::sync::Arc;

/// The legacy CRT module that pre-UCRT mingw binaries import directly.
const MSVCRT: &str = "msvcrt.dll";
use crate::imports::{ImportRegistry, Win64Args};
use crate::memory::{GuestMemory, MemoryError, PROCESS_HEAP};

/// The exit for a request the runtime does not model.
const RUNTIME_LIMIT: ExitReason = ExitReason::IllegalInstruction(0xFE);
/// Windows x64 internal standard-stream allocation: the public FILE is its
/// first pointer-sized member. The first three fields are the live unbuffered
/// pointer, base and count; the remaining fields reserve the CRT object layout.
const FILE_BYTES: u64 = 88;
/// The most a format string or one `fwrite` or `fputs` may hold.
const MAX_TRANSFER: u64 = 1 << 20;
/// The longest file name or mode string `fopen` reads, in bytes.
const MAX_NAME: u64 = 260;
/// The most each captured stream keeps. Writing past it stops the guest.
pub const MAX_CAPTURED_OUTPUT: usize = 16 << 20;

/// Option bits of `__stdio_common_vfprintf` (corecrt_stdio_config.h). The
/// wide-specifier bit concerns the wide functions and changes nothing this
/// engine formats. The other two say how floating point is written. Any
/// other bit stops the guest.
const LEGACY_WIDE_SPECIFIERS: u64 = 0x04;
// PHOENIX 188: corecrt_stdio_config.h bit 3; bounded legacy wide-buffer support.
const LEGACY_MSVCRT_COMPATIBILITY: u64 = 0x08;
const LEGACY_THREE_DIGIT_EXPONENTS: u64 = 0x10;
const STANDARD_ROUNDING: u64 = 0x20;
/// `__stdio_common_vsprintf` only: which termination and result rules of the
/// buffer forms apply (corecrt_stdio_config.h). The generated code of a
/// mingw-w64 `snprintf` or `sprintf` passes the standard bit, and `_snprintf`
/// the legacy one. Setting both contradicts itself and stops the guest.
const LEGACY_VSPRINTF_NULL_TERMINATION: u64 = 0x01;
const STANDARD_SNPRINTF_BEHAVIOR: u64 = 0x02;
const KNOWN_OPTIONS: u64 = LEGACY_WIDE_SPECIFIERS
    | LEGACY_THREE_DIGIT_EXPONENTS
    | STANDARD_ROUNDING
    | LEGACY_VSPRINTF_NULL_TERMINATION
    | STANDARD_SNPRINTF_BEHAVIOR;

/// `_IOFBF`, `_IOLBF` and `_IONBF` (stdio.h).
const IOFBF: i32 = 0x0000;
const IOLBF: i32 = 0x0040;
const IONBF: i32 = 0x0004;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Input,
    Output,
    Error,
    /// A stream `fopen` returned, by the address of its `FILE` object.
    File(u64),
}

#[derive(Default)]
pub(super) struct StandardStreams {
    /// Guest address of the three `FILE` objects, `stdin` first.
    files: Option<u64>,
    /// Guest address of the legacy CRT's `__iob_func` array: three 48-byte
    /// `_iobuf` objects. Allocated on first use, as on Windows.
    legacy_files: Option<u64>,
    output: Vec<u8>,
    error: Vec<u8>,
    /// The streams `fopen` has open.
    opened: FileStreams,
    /// Guest blocks that the services returning memory hand out.
    scratch: Scratch,
    /// What the guest reads from `stdin` (#467).
    input: Input,
    /// The static buffer `tmpnam` uses when its argument is null, allocated
    /// once, as the CRT keeps one.
    temporary_static: u64,
    /// The orientations of the two captured outputs, as on the file
    /// streams: 0 unoriented, 1 byte, 2 wide.
    output_orientation: u8,
    error_orientation: u8,
    /// The process working directory, in the drive's lowercase
    /// backslash-separated key form with the empty string as the volume
    /// root. One process owns one, exactly as Windows shares the current
    /// directory between the CRT and the kernel file surface: `_chdir`
    /// moves it, a spawned child inherits a copy of it, and relative file
    /// paths resolve against it (#1336).
    cwd: String,
}

/// The standard input: bytes the host supplied before the run, after the
/// text-mode replacement of CR LF with LF. It is bounded so that a run stays
/// deterministic; the limit is the CLI's, not the runtime's.
#[derive(Default)]
struct Input {
    bytes: Vec<u8>,
    position: usize,
    /// A byte retained by stdio ahead of the underlying input cursor.
    pushback: Option<u8>,
    /// True after the FILE stream itself has read a byte.
    read_from_stdio: bool,
    /// The C orientation, as on the file streams: 0 unoriented, 1 byte,
    /// 2 wide.
    orientation: u8,
    /// The end-of-file indicator set when a read meets the end.
    eof: bool,
}

impl Input {
    /// Up to `limit` bytes, consuming them, for `_read` on descriptor 0.
    /// A positive-length request that finds no bytes sets the indicator.
    fn take(&mut self, limit: usize) -> Vec<u8> {
        if limit == 0 {
            return Vec::new();
        }
        let count = limit.min(self.bytes.len() - self.position);
        let out = self.bytes[self.position..self.position + count].to_vec();
        self.position += count;
        if count == 0 {
            self.eof = true;
        }
        out
    }

    fn take_stdio(&mut self, limit: usize) -> Vec<u8> {
        if limit == 0 {
            return Vec::new();
        }
        let bytes = match self.pushback.take() {
            Some(byte) if limit == 1 => vec![byte],
            Some(byte) => {
                let mut bytes = vec![byte];
                bytes.extend(self.take(limit - 1));
                bytes
            }
            None => self.take(limit),
        };
        // The captured input is finite, so a short stdio read has met EOF.
        self.eof |= bytes.len() < limit;
        self.read_from_stdio |= !bytes.is_empty();
        bytes
    }

    fn reset_pushback(&mut self) {
        self.pushback = None;
        self.read_from_stdio = false;
    }

    fn orient(&mut self, wide: bool) -> bool {
        let wanted = if wide { 2 } else { 1 };
        if self.orientation == 0 {
            self.orientation = wanted;
        }
        self.orientation == wanted
    }

    /// One character, or none at the end. Meeting the end sets the
    /// indicator, even when characters came before it in the same read.
    fn character(&mut self) -> Option<u8> {
        let byte = self.pushback.take().or_else(|| self.raw_character());
        self.read_from_stdio |= byte.is_some();
        byte
    }

    fn raw_character(&mut self) -> Option<u8> {
        match self.bytes.get(self.position) {
            Some(&byte) => {
                self.position += 1;
                Some(byte)
            }
            None => {
                self.eof = true;
                None
            }
        }
    }
}

/// A formatted read commits the cursor and pushback together after the
/// scanner finishes its guest writes.
struct InputScan<'a> {
    bytes: &'a [u8],
    position: usize,
    pushback: Option<u8>,
}

impl super::crt_scan::Source for InputScan<'_> {
    fn peek(&mut self) -> Result<Option<u8>, MemoryError> {
        Ok(self
            .pushback
            .or_else(|| self.bytes.get(self.position).copied()))
    }

    fn take(&mut self) {
        if self.pushback.take().is_none() {
            self.position += 1;
        }
    }
}

/// Guest blocks in the process heap that the C runtime services which return
/// memory write into. A block stays valid until the next call that fills it
/// again, which is what the documentation of `strerror` asks for.
#[derive(Default)]
struct Scratch {
    /// The block `strerror` writes its message into, and its size.
    message: Option<(u64, u64)>,
    /// The block `localeconv` returns.
    locale: Option<u64>,
}

/// What a service returns when it fails with a result and an `errno` value:
/// the handler sets `errno` to the second field and returns the first.
pub(super) struct Failed<T>(pub T, pub u32);

pub(super) type Outcome<T> = Result<Result<T, Failed<T>>, ExitReason>;

pub(super) fn fault(error: MemoryError) -> ExitReason {
    ExitReason::MemoryFault(error)
}

/// The bytes of the C string at `address`, without its terminator.
impl StandardStreams {
    /// A narrow file name resolved against the working directory, exactly
    /// as the CRT resolves relative paths against it on Windows (#1336).
    fn drive_name_resolved(
        &self,
        memory: &GuestMemory,
        name: u64,
    ) -> Result<Option<Option<String>>, ExitReason> {
        if name == 0 {
            return Ok(None);
        }
        let bytes = c_string(memory, name, MAX_NAME + 1).map_err(fault)?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_NAME {
            return Ok(None);
        }
        Ok(Some(self.resolve_path(&bytes)))
    }

    /// The wide form of `drive_name_resolved`, ASCII like the wide names
    /// the CRT wide file services take.
    fn drive_name_wide_resolved(
        &self,
        memory: &GuestMemory,
        name: u64,
    ) -> Result<Option<Option<String>>, ExitReason> {
        if name == 0 {
            return Ok(None);
        }
        let mut units = Vec::new();
        for index in 0..MAX_NAME + 1 {
            let unit = memory.read_u16(name + index * 2).map_err(fault)?;
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        if units.len() as u64 > MAX_NAME || units.is_empty() {
            return Ok(None);
        }
        if !units.iter().all(|&unit| unit < 0x80) {
            return Ok(Some(None));
        }
        let bytes: Vec<u8> = units.iter().map(|&unit| unit as u8).collect();
        Ok(Some(self.resolve_path(&bytes)))
    }
}

include!("crt_streams_parts/format.rs");

impl StandardStreams {}
include!("crt_streams_parts/streams_impl_first.rs");
impl StandardStreams {}
include!("crt_streams_parts/streams_impl_second.rs");
impl StandardStreams {}

include!("crt_streams_parts/registration.rs");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::GuestMemory;
    use crate::services::ObjectState;

    #[test]
    fn lxxxv_narrow_rejections_preserve_output_buffer() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        let format = 0x10000;
        let output = 0x10100;
        let sentinel = [0xa5; 16];
        for (options, locale, template) in [
            (1u64 << 63, 0u64, &b"ok\0"[..]),
            (0, 0x10200, &b"ok\0"[..]),
            (
                LEGACY_VSPRINTF_NULL_TERMINATION | STANDARD_SNPRINTF_BEHAVIOR,
                0,
                &b"ok\0"[..],
            ),
            (0, 0, &b"%Z\0"[..]),
            (0, 0, &b"%999999999s\0"[..]),
        ] {
            memory.write_bytes(format, template).unwrap();
            memory.write_bytes(output, &sentinel).unwrap();
            assert!(matches!(
                print_to_buffer(&mut memory, options, output, 16, format, locale, 0),
                Err(ExitReason::IllegalInstruction(0xfe))
            ));
            let mut actual = [0; 16];
            memory.read_bytes(output, &mut actual).unwrap();
            assert_eq!(actual, sentinel);
        }
    }

    #[test]
    fn lxxxv_narrow_standard_output_remains_unchanged() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_bytes(0x10000, b"ok\0").unwrap();
        memory.write_bytes(0x10100, &[0xa5; 4]).unwrap();
        assert!(matches!(
            print_to_buffer(
                &mut memory,
                STANDARD_SNPRINTF_BEHAVIOR,
                0x10100,
                4,
                0x10000,
                0,
                0
            ),
            Ok(Ok(2))
        ));
        let mut actual = [0; 4];
        memory.read_bytes(0x10100, &mut actual).unwrap();
        assert_eq!(actual, [b'o', b'k', 0, 0xa5]);
    }

    #[test]
    fn lxxxvii_ascii_wide_conversion_and_bounds() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory
            .write_bytes(0x10200, &[b'a', 0, b'b', 0, b'c', 0, 0, 0])
            .unwrap();
        for (template, argument, expected) in [
            (&b"%ls\0"[..], 0x10200u64, &b"abc"[..]),
            (&b"%S\0"[..], 0x10200, &b"abc"[..]),
            (&b"%ws\0"[..], 0x10200, &b"abc"[..]),
            (&b"%5.2ls\0"[..], 0x10200, &b"   ab"[..]),
            (&b"%-5.2S\0"[..], 0x10200, &b"ab   "[..]),
            (&b"%lc\0"[..], 65, &b"A"[..]),
            (&b"%C\0"[..], 65, &b"A"[..]),
            (&b"%3C\0"[..], 65, &b"  A"[..]),
            (&b"%.0ls\0"[..], 0xdead0000, &b""[..]),
        ] {
            memory.write_bytes(0x10000, template).unwrap();
            memory.write_bytes(0x10100, &[0xa5; 16]).unwrap();
            memory
                .write_bytes(0x10300, &argument.to_le_bytes())
                .unwrap();
            let result = print_to_buffer(
                &mut memory,
                STANDARD_SNPRINTF_BEHAVIOR,
                0x10100,
                16,
                0x10000,
                0,
                0x10300,
            );
            assert!(matches!(result, Ok(Ok(n)) if n == expected.len() as i32));
            let mut actual = [0u8; 16];
            memory.read_bytes(0x10100, &mut actual).unwrap();
            assert_eq!(&actual[..expected.len()], expected);
            assert_eq!(actual[expected.len()], 0);
            assert!(actual[expected.len() + 1..].iter().all(|b| *b == 0xa5));
        }
        memory.write_bytes(0x10000, b"%lc\0").unwrap();
        memory
            .write_bytes(0x10300, &0x00e9u64.to_le_bytes())
            .unwrap();
        memory.write_bytes(0x10100, &[0xa5; 16]).unwrap();
        assert!(matches!(
            print_to_buffer(&mut memory, 2, 0x10100, 16, 0x10000, 0, 0x10300),
            Ok(Ok(1))
        ));
        let mut actual = [0u8; 16];
        memory.read_bytes(0x10100, &mut actual).unwrap();
        assert_eq!(actual[0], 0xe9);
        assert_eq!(actual[1], 0);
        assert_eq!(&actual[2..], &[0xa5; 14]);
    }

    #[test]
    fn lxxxviii_legacy_narrow_reference_subset() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_bytes(0x10200, b"abcdef\0").unwrap();
        memory
            .write_bytes(
                0x10400,
                &[97, 0, 98, 0, 99, 0, 100, 0, 101, 0, 102, 0, 0, 0],
            )
            .unwrap();
        let cases: &[(&[u8], u64, u64, &[u8], i32)] = &[
            (b"hello %%\0", 0, 32, b"hello %\0", 7),
            (b"%s\0", 0x10200, 32, b"abcdef\0", 6),
            (b"%s\0", 0x10200, 4, b"abc\0", 6),
            (b"%s\0", 0x10200, 0, b"", 6),
            (b"%+08d\0", 42, 32, b"+0000042\0", 8),
            (b"%#x\0", 42, 32, b"0x2a\0", 4),
            (b"%ls\0", 0x10400, 32, b"abcdef\0", 6),
            (b"%S\0", 0x10400, 32, b"abcdef\0", 6),
            (b"%lc\0", 65, 32, b"A\0", 1),
            (b"%C\0", 65, 32, b"A\0", 1),
            (b"%-8.3ls\0", 0x10400, 32, b"abc     \0", 8),
        ];
        for &(template, argument, capacity, expected, count) in cases {
            memory.write_bytes(0x10000, template).unwrap();
            memory
                .write_bytes(0x10300, &argument.to_le_bytes())
                .unwrap();
            for options in [2, 10] {
                memory.write_bytes(0x10100, &[0xa5; 40]).unwrap();
                let buffer = if capacity == 0 { 0 } else { 0x10100 };
                assert!(
                    matches!(print_to_buffer(&mut memory, options, buffer, capacity, 0x10000, 0, 0x10300), Ok(Ok(n)) if n == count)
                );
                let mut actual = [0; 40];
                memory.read_bytes(0x10100, &mut actual).unwrap();
                assert_eq!(&actual[..expected.len()], expected);
                assert!(actual[expected.len()..].iter().all(|b| *b == 0xa5));
            }
        }
    }

    #[test]
    fn lxxxviii_legacy_unverified_cases_preserve_output() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        for (options, locale, template, argument) in [
            (10u64, 0u64, &b"%Z\0"[..], 0u64),
            (10, 0x10400, &b"ok\0"[..], 0),
            (8, 0, &b"ok\0"[..], 0),
            (10 | (1u64 << 63), 0, &b"ok\0"[..], 0),
        ] {
            memory.write_bytes(0x10000, template).unwrap();
            memory
                .write_bytes(0x10300, &argument.to_le_bytes())
                .unwrap();
            memory.write_bytes(0x10100, &[0xa5; 40]).unwrap();
            assert!(matches!(
                print_to_buffer(&mut memory, options, 0x10100, 32, 0x10000, locale, 0x10300),
                Err(ExitReason::IllegalInstruction(0xfe))
            ));
            let mut actual = [0; 40];
            memory.read_bytes(0x10100, &mut actual).unwrap();
            assert_eq!(actual, [0xa5; 40]);
        }
    }

    #[test]
    fn lxxxix_utf8_wide_padding_uses_units_through_service_handler() {
        let state = Arc::new(ServicesState::new(Arc::new(super::super::MockClock::new(
            0,
        ))));
        let locale = 0x10f00;
        state
            .crt_format_locales
            .lock()
            .unwrap()
            .insert(locale, crt_format::GuestEncoding::Utf8);
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_bytes(0x10000, b"%-12.4ls\0").unwrap();
        memory
            .write_bytes(0x10300, &0x10400u64.to_le_bytes())
            .unwrap();
        for (at, unit) in [b'A' as u16, 0x00e9, b'Z' as u16, 0].iter().enumerate() {
            memory.write_u16(0x10400 + 2 * at as u64, *unit).unwrap();
        }
        for options in [2, 10] {
            memory.write_bytes(0x10100, &[0xa5; 32]).unwrap();
            let mut context = crate::runtime::ServiceContext {
                state: &state,
                teb: 0,
                memory: &mut memory,
            };
            assert_eq!(
                super::super::handlers::vsprintf(
                    &mut context,
                    options,
                    0x10100,
                    32,
                    0x10000,
                    locale,
                    0x10300
                ),
                Ok(13)
            );
            let mut actual = [0; 32];
            memory.read_bytes(0x10100, &mut actual).unwrap();
            assert_eq!(&actual[..14], b"A\xc3\xa9Z         \0");
            assert!(actual[14..].iter().all(|&byte| byte == 0xa5));
        }
    }

    #[test]
    fn lxxxix_encoding_errors_terminate_buffer_and_report_eilseq() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        memory.write_bytes(0x10000, b"%lc\0").unwrap();
        memory
            .write_bytes(0x10300, &0x65e5u64.to_le_bytes())
            .unwrap();
        memory.write_bytes(0x10100, &[0xa5; 8]).unwrap();
        assert!(matches!(
            print_to_buffer_with_encoding(
                &mut memory,
                2,
                0x10100,
                8,
                0x10000,
                0,
                0x10300,
                crt_format::GuestEncoding::Windows1252
            ),
            Ok(Err(Failed(0, EILSEQ)))
        ));
        let mut actual = [0; 8];
        memory.read_bytes(0x10100, &mut actual).unwrap();
        assert_eq!(actual, [0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);

        memory.write_bytes(0x10000, b"%ls\0").unwrap();
        memory
            .write_bytes(0x10300, &0x10400u64.to_le_bytes())
            .unwrap();
        memory.write_u16(0x10400, 0xd83d).unwrap();
        memory.write_u16(0x10402, 0).unwrap();
        memory.write_bytes(0x10100, &[0xa5; 8]).unwrap();
        assert!(matches!(
            print_to_buffer_with_encoding(
                &mut memory,
                10,
                0x10100,
                8,
                0x10000,
                0,
                0x10300,
                crt_format::GuestEncoding::Utf8
            ),
            Ok(Err(Failed(-1, EILSEQ)))
        ));
        memory.read_bytes(0x10100, &mut actual).unwrap();
        assert_eq!(actual, [0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);
    }

    #[test]
    fn lxxxix_measured_unrepresentable_wide_character_returns_zero() {
        let mut memory = GuestMemory::new();
        memory
            .map_region(
                0x10000,
                0x1000,
                crate::memory::MemoryPermissions::READ_WRITE,
            )
            .unwrap();
        for (encoding, unit) in [
            (crt_format::GuestEncoding::Windows1252, 0x65e5u64),
            (crt_format::GuestEncoding::CSingleByte, 0x20acu64),
            (crt_format::GuestEncoding::Cp932Measured, 0x20acu64),
        ] {
            memory.write_bytes(0x10300, &unit.to_le_bytes()).unwrap();
            for template in [b"%lc\0".as_slice(), b"%C\0"] {
                memory.write_bytes(0x10000, template).unwrap();
                for options in [2, 10] {
                    memory.write_bytes(0x10100, &[0xa5; 8]).unwrap();
                    assert!(matches!(
                        print_to_buffer_with_encoding(
                            &mut memory,
                            options,
                            0x10100,
                            8,
                            0x10000,
                            0,
                            0x10300,
                            encoding
                        ),
                        Ok(Err(Failed(0, EILSEQ)))
                    ));
                    let mut actual = [0; 8];
                    memory.read_bytes(0x10100, &mut actual).unwrap();
                    assert_eq!(actual, [0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);
                }
            }
        }
    }

    #[test]
    fn lxxxix_windows_reference_matrix_reports_all_supported_rows() {
        let source = include_str!(
            "../../../../fixtures/crt-reference/phoenix_lxxxix_crt_reference_vectors.tsv"
        );
        let decode = |hex: &str| -> Vec<u8> {
            hex.as_bytes()
                .chunks_exact(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        };
        let mut matches = 0usize;
        let mut unsupported = 0usize;
        let mut mismatches = Vec::new();
        for (index, line) in source.lines().enumerate() {
            let fields: Vec<_> = line.split('\t').collect();
            assert_eq!(fields.len(), 12, "matrix row {index}");
            let case = fields[0];
            let encoding = match fields[1] {
                // The reference machine's default locale was measured as CP1252.
                "default" | "cp1252" => crt_format::GuestEncoding::Windows1252,
                "C" => crt_format::GuestEncoding::CSingleByte,
                "utf8" => crt_format::GuestEncoding::Utf8,
                "cp932" => crt_format::GuestEncoding::Cp932Measured,
                other => panic!("unknown reference locale {other}"),
            };
            let capacity: u64 = fields[3].parse().unwrap();
            for (option_index, options) in [2, 10].into_iter().enumerate() {
                let expected_offset = 6 + option_index * 3;
                let expected_count: i32 = fields[expected_offset].parse().unwrap();
                let expected_errno: u32 = fields[expected_offset + 1].parse().unwrap();
                let expected_buffer = decode(fields[expected_offset + 2]);
                let mut memory = GuestMemory::new();
                memory
                    .map_region(
                        0x10000,
                        0x1000,
                        crate::memory::MemoryPermissions::READ_WRITE,
                    )
                    .unwrap();
                let mut template = fields[2].as_bytes().to_vec();
                template.push(0);
                memory.write_bytes(0x10000, &template).unwrap();
                memory
                    .write_bytes(0x10100, &vec![0xa5; expected_buffer.len()])
                    .unwrap();
                let argument = decode(fields[5]);
                let slot = match fields[4] {
                    "utf16le" | "bytes" => {
                        memory.write_bytes(0x10400, &argument).unwrap();
                        0x10400u64
                    }
                    "u64_slot" | "f64_bits" => u64::from_be_bytes(argument.try_into().unwrap()),
                    "none" => 0,
                    other => panic!("unknown reference argument {other}"),
                };
                memory.write_bytes(0x10300, &slot.to_le_bytes()).unwrap();
                let result = print_to_buffer_with_encoding(
                    &mut memory,
                    options,
                    0x10100,
                    capacity,
                    0x10000,
                    0,
                    0x10300,
                    encoding,
                );
                let (count, errno) = match result {
                    Ok(Ok(count)) => (count, 0),
                    Ok(Err(Failed(count, errno))) => (count, errno),
                    Err(_) => {
                        unsupported += 1;
                        continue;
                    }
                };
                let mut actual_buffer = vec![0; expected_buffer.len()];
                memory.read_bytes(0x10100, &mut actual_buffer).unwrap();
                if (count, errno, actual_buffer.as_slice())
                    == (expected_count, expected_errno, expected_buffer.as_slice())
                {
                    matches += 1;
                } else {
                    mismatches.push(format!("row {index} {case} {} options {options:#x}: got ({count}, {errno}, {}), expected ({expected_count}, {expected_errno}, {})", fields[1], actual_buffer.iter().take(16).map(|b| format!("{b:02x}")).collect::<String>(), expected_buffer.iter().take(16).map(|b| format!("{b:02x}")).collect::<String>()));
                }
            }
        }
        eprintln!(
            "LXXXIX Windows reference: {matches} matches, {} mismatches, {unsupported} explicitly unsupported out of 950 option cases",
            mismatches.len()
        );
        assert_eq!(matches + unsupported + mismatches.len(), 950);
        assert_eq!(
            unsupported, 0,
            "reference cases must not be silently skipped"
        );
        assert_eq!(matches, 950, "all measured option cases must match");
        assert!(
            mismatches.is_empty(),
            "{}",
            mismatches
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    #[test]
    fn phoenix_ci_buffer_fields_follow_live_stream_layout_and_lifetime() {
        let (mut streams, mut memory, mut drive) = fixture();
        // Opened streams work even before any standard UCRT stream exists.
        let file = streams
            .opened
            .open(&mut memory, &mut drive, b"ci", b"w+", false)
            .unwrap();
        let fields = streams.standard_buffer_fields(file).unwrap();
        assert_eq!(fields, [file + 16, file, file + 8]);
        assert_eq!(memory.read_u64(fields[0]).unwrap(), 0);
        assert_eq!(memory.read_u64(fields[1]).unwrap(), 0);
        assert_eq!(memory.read_u32(fields[2]).unwrap(), 0);
        memory.write_u32(fields[2], 0xffff_ffff).unwrap();
        assert_eq!(memory.read_u32(file + 8).unwrap(), 0xffff_ffff);
        memory.write_u32(fields[2], 0).unwrap();
        assert!(streams.standard_buffer_fields(file + 1).is_err());
        assert!(streams.opened.close(&mut memory, &mut drive, file));
        assert!(streams.standard_buffer_fields(file).is_err());
        let temp = streams
            .opened
            .open_temporary(&mut memory, &mut drive)
            .unwrap();
        let fields = streams.standard_buffer_fields(temp).unwrap();
        assert_eq!(fields, [temp + 16, temp, temp + 8]);
        assert_eq!(memory.read_u64(fields[0]).unwrap(), 0);
        assert_eq!(memory.read_u32(fields[2]).unwrap(), 0);
        assert!(streams.opened.close(&mut memory, &mut drive, temp));
        let fd = streams
            .opened
            .open_descriptor(&mut drive, b"ci", 1, false)
            .unwrap();
        let fdfile = streams
            .opened
            .fdopen_stream(&mut memory, &drive, fd, false)
            .unwrap();
        assert_eq!(
            streams.standard_buffer_fields(fdfile).unwrap(),
            [fdfile + 16, fdfile, fdfile + 8]
        );
        assert_eq!(memory.read_u64(fdfile + 16).unwrap(), 0);
        assert!(streams.opened.close(&mut memory, &mut drive, fdfile));
        let legacy = streams.materialize_legacy_files(&mut memory).unwrap();
        for n in 0..3 {
            let at = legacy + n * LEGACY_FILE_BYTES;
            assert_eq!(
                streams.standard_buffer_fields(at).unwrap(),
                [at + 16, at, at + 8]
            );
            let std = streams.file(&mut memory, n as u32).unwrap();
            assert_eq!(
                streams.standard_buffer_fields(std).unwrap(),
                [std + 8, std, std + 16]
            );
        }
        assert!(streams.standard_buffer_fields(0x1234).is_err());
    }

    fn fixture() -> (StandardStreams, GuestMemory, ObjectState) {
        let memory = GuestMemory::new();
        (StandardStreams::default(), memory, ObjectState::default())
    }

    /// A relative file name resolves against the working directory exactly
    /// as the CRT resolves it on Windows: `_chdir` into `x` makes `d` the
    /// drive's `x\\d`, while absolute input passes through unchanged, so
    /// tar's extraction after its chdir creates the archive's members under
    /// the target directory (#1336).
    #[test]
    fn relative_paths_resolve_against_the_working_directory() {
        let (mut streams, _memory, _drive) = fixture();
        assert_eq!(streams.resolve_path(b"d"), Some("d".to_owned()));
        streams.set_working_directory("x".to_owned());
        assert_eq!(streams.resolve_path(b"d"), Some("x\\d".to_owned()));
        assert_eq!(streams.resolve_path(b"./d"), Some("x\\d".to_owned()));
        assert_eq!(streams.resolve_path(b"..\\d"), Some("d".to_owned()));
        // An absolute name is already resolved: applying the resolution
        // again is idempotent, as the open paths resolving before the
        // drive's own canonicalisation rely on.
        assert_eq!(streams.resolve_path(b"c:\\y\\d"), Some("y\\d".to_owned()));
        // The copy a spawned child inherits keeps the directory at spawn
        // time, and the parent's later moves do not reach it, as on Windows.
        let child = streams.inherit_for_spawn();
        streams.set_working_directory("moved".to_owned());
        assert_eq!(child.resolve_path(b"d"), Some("x\\d".to_owned()));
        assert_eq!(streams.resolve_path(b"d"), Some("moved\\d".to_owned()));
    }

    /// A redirection `_dup2` onto a standard number routes the standard
    /// stream's writes through the descriptor machinery into the file, as
    /// the CRT writes its streams through descriptors 1 and 2; restoring
    /// the standard wiring returns the writes to the capture.
    #[test]
    fn standard_stream_writes_follow_a_rewired_descriptor_and_return_on_restore() {
        let (mut streams, mut memory, mut drive) = fixture();
        let _file = streams
            .opened
            .open(&mut memory, &mut drive, b"target", b"w", false)
            .expect("open");
        let file_fd = streams
            .opened
            .open_descriptor(&mut drive, b"target", 1, false)
            .expect("write descriptor");
        // The same write through the descriptor itself succeeds, so the
        // assertions below isolate the routing rather than the file.
        streams
            .opened
            .descriptor_write(&mut drive, file_fd, b"direct")
            .expect("direct write");
        // The shell's redirection frame saves stdout before rewiring it:
        // the duplication happens while 1 is still the standard stream.
        let saved = streams.opened.descriptor_duplicate(1).expect("save stdout");
        // Dup2 the file onto 1: writes through the stdout stream must reach
        // the file rather than the capture.
        streams
            .opened
            .descriptor_duplicate2(&mut memory, &mut drive, file_fd, 1)
            .expect("dup2 onto stdout");
        streams
            .write(&mut drive, Stream::Output, b"redirected")
            .expect("write")
            .expect("no errno");
        assert!(streams.output().is_empty());
        assert_eq!(
            drive.drive_file_bytes("target").as_deref(),
            Some(&b"directredirected"[..])
        );
        // Restoring the standard wiring - `_dup2` of a saved copy of the
        // standard stream back onto 1 - returns the writes to the capture.
        streams
            .opened
            .descriptor_duplicate2(&mut memory, &mut drive, saved, 1)
            .expect("restore stdout");
        streams
            .write(&mut drive, Stream::Output, b"captured")
            .expect("write")
            .expect("no errno");
        assert_eq!(streams.output(), b"captured");
    }

    /// Closing a standard stream is legal: awk and other filter applets
    /// close their input when it reaches EOF, before exit, and the CRT does
    /// not reserve the standard streams (#1273). The close marks the
    /// descriptor closed exactly as `_close` of it does, every later
    /// operation fails, and a second close has nothing to close.
    #[test]
    fn fclose_of_a_standard_stream_closes_the_descriptor_once() {
        let (mut streams, mut memory, mut drive) = fixture();
        let stdin = streams.file(&mut memory, 0).expect("stdin object");
        // The close succeeds rather than stopping the guest.
        let closed = streams
            .close(&mut memory, &mut drive, stdin)
            .expect("no stop");
        assert!(matches!(closed, Ok(0)));
        // The descriptor is marked closed exactly as `_close(0)` marks it.
        assert!(streams.opened.closed[0]);
        // A second close fails rather than closing again.
        let twice = streams
            .close(&mut memory, &mut drive, stdin)
            .expect("no stop");
        assert!(twice.is_err());
    }

    /// A spawned child inherits a position snapshot of each file-backed
    /// descriptor, and the positions it leaves behind write back into the
    /// parent's streams: one advancing position across the two processes.
    #[test]
    fn spawn_inheritance_snapshots_positions_and_writes_the_childs_back() {
        let (mut parent, memory, mut drive) = fixture();
        drive.drive_create("shared");
        drive.drive_write("shared", 0, b"0123456789");
        let fd = parent
            .opened
            .open_descriptor(&mut drive, b"shared", 0, false)
            .expect("parent descriptor");
        let _ = memory;
        let _ = fd;
        // The parent reads two bytes before spawning: position 2 carries.
        let read = parent
            .opened
            .descriptor_read(&drive, fd, 2)
            .expect("parent read");
        assert_eq!(read, b"01");
        let mut child = parent.opened.inherit_for_spawn();
        // The child reads at the inherited position, not at the start.
        let child_fd = fd;
        let read = child
            .descriptor_read(&drive, child_fd, 2)
            .expect("child read");
        assert_eq!(read, b"23");
        // The positions the child leaves write back: the parent continues
        // where the child stopped, as one shared open file description.
        parent.opened.absorb_child_positions(&child);
        let read = parent
            .opened
            .descriptor_read(&drive, fd, 2)
            .expect("parent continues");
        assert_eq!(read, b"45");
    }
}

fn phoenix_print_narrow_max(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    maximum: u64,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    if maximum == 0 && buffer == 0 && count == 0 {
        return Ok(Ok(0));
    }
    if buffer == 0 || count == 0 {
        return Ok(Err(Failed(-1, EINVAL)));
    }
    if format == 0 {
        memory.write_u8(buffer, 0).map_err(fault)?;
        return Ok(Err(Failed(-1, EINVAL)));
    }
    let mut text = match formatted(memory, options, format, locale, arguments, true)? {
        Formatted::Invalid => {
            memory.write_u8(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(-1, EINVAL)));
        }
        Formatted::EncodingPartial(_) | Formatted::Encoding => {
            memory.write_u8(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(-1, EILSEQ)));
        }
        Formatted::EncodingCharacter => {
            memory.write_u8(buffer, 0).map_err(fault)?;
            return Ok(Err(Failed(0, EILSEQ)));
        }
        Formatted::Text(text) => text,
    };
    let len = text.len() as u64;
    if len >= count && maximum != u64::MAX && maximum >= count {
        memory.write_u8(buffer, 0).map_err(fault)?;
        return Ok(Err(Failed(-1, ERANGE)));
    }
    let capacity = maximum.min(count - 1);
    text.truncate(len.min(capacity) as usize);
    text.push(0);
    memory.write_bytes(buffer, &text).map_err(fault)?;
    Ok(Ok(if len > capacity { -1 } else { len as i32 }))
}

pub(super) fn register_phoenix_private_format(registry: &mut ImportRegistry) {
    use crate::imports::ServiceStatus;
    const P: &str = "api-ms-win-crt-private-l1-1-0.dll";
    for (name, kind) in [
        ("_o___stdio_common_vswprintf_s", 0),
        ("_o___stdio_common_vswprintf", 1),
        ("_o___stdio_common_vsprintf_s", 2),
        ("_o___stdio_common_vsprintf", 3),
        ("_o___stdio_common_vsnprintf_s", 4),
    ] {
        registry.register_with_status(P, name, ServiceStatus::Partial, move |a, c, m| {
            let result = if kind == 4 {
                let f = a.get(4, m).map_err(fault)?;
                let l = a.get(5, m).map_err(fault)?;
                let v = a.get(6, m).map_err(fault)?;
                phoenix_print_narrow_max(m, a.rcx, a.rdx, a.r8, a.r9, f, l, v)
            } else {
                let l = a.get(4, m).map_err(fault)?;
                let v = a.get(5, m).map_err(fault)?;
                match kind {
                    0 => print_to_wide_secure(m, a.rcx, a.rdx, a.r8, None, a.r9, l, v),
                    1 => print_to_wide_buffer(m, a.rcx, a.rdx, a.r8, a.r9, l, v),
                    2 => print_to_buffer_secure(m, a.rcx, a.rdx, a.r8, a.r9, l, v),
                    _ => print_to_buffer(m, a.rcx, a.rdx, a.r8, a.r9, l, v),
                }
            }?;
            let value = match result {
                Ok(value) => value,
                Err(Failed(value, error)) => {
                    super::phoenix_private_crt::set_errno(m, c.gs_base, error)?;
                    value
                }
            };
            Ok(u64::from(value as u32))
        });
    }
}

// PHOENIX 199: reuse the formatter, but use the public UCRT errno domain.
pub(super) fn register_batch199(r: &mut ImportRegistry) {
    use crate::imports::ServiceStatus;
    const M: &str = "api-ms-win-crt-stdio-l1-1-0.dll";
    if r.binding(M, "__stdio_common_vsnprintf_s").is_none() {
        r.register_with_status(
            M,
            "__stdio_common_vsnprintf_s",
            ServiceStatus::Partial,
            |a, c, m| {
                let f = a.get(4, m).map_err(fault)?;
                let l = a.get(5, m).map_err(fault)?;
                let v = a.get(6, m).map_err(fault)?;
                let result = phoenix_print_narrow_max(m, a.rcx, a.rdx, a.r8, a.r9, f, l, v)?;
                let value = match result {
                    Ok(value) => value,
                    Err(Failed(value, error)) => {
                        super::crt::set_errno(m, c.gs_base, error)?;
                        value
                    }
                };
                Ok(value as u32 as u64)
            },
        );
    }
}
