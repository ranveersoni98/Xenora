/// The input of `__stdio_common_vsscanf`: the guest string, up to its
/// terminator or `limit` characters, read only as far as the conversions
/// need it.
struct GuestString<'m> {
    memory: &'m GuestMemory,
    address: u64,
    at: u64,
    limit: u64,
}

impl Source for GuestString<'_> {
    fn peek(&mut self) -> Result<Option<u8>, MemoryError> {
        if self.at == self.limit {
            return Ok(None);
        }
        let address = self
            .address
            .checked_add(self.at)
            .ok_or(MemoryError::Overflow)?;
        match self.memory.read_u8(address)? {
            0 => {
                // The terminator ends the input for good.
                self.limit = self.at;
                Ok(None)
            }
            byte => Ok(Some(byte)),
        }
    }

    fn take(&mut self) {
        self.at += 1;
    }
}

/// `CTRL+Z`, which ends the input of a text-mode stream ("fopen, _wfopen").
const CTRL_Z: u8 = 0x1A;

/// A stream's bytes from `at`, which is where the next read starts and,
/// once a scan has returned, the stream's new position. In text mode a CR
/// LF pair is read as one line feed and `CTRL+Z` ends the input, as the
/// `fopen` page says; a CR alone stays. The standard input is already
/// translated when it is supplied, so it is read with `text` false.
pub(super) struct Bytes<'b> {
    pub(super) bytes: &'b [u8],
    pub(super) at: usize,
    pub(super) text: bool,
}

impl Bytes<'_> {
    /// A CR LF pair at `at` in text mode.
    fn pair(&self) -> bool {
        self.text
            && self.bytes.get(self.at) == Some(&b'\r')
            && self.bytes.get(self.at + 1) == Some(&b'\n')
    }
}

impl Source for Bytes<'_> {
    fn peek(&mut self) -> Result<Option<u8>, MemoryError> {
        Ok(match self.bytes.get(self.at) {
            Some(&CTRL_Z) if self.text => None,
            Some(_) if self.pair() => Some(b'\n'),
            byte => byte.copied(),
        })
    }

    fn take(&mut self) {
        self.at += if self.pair() { 2 } else { 1 };
    }
}

/// Arguments from the guest's `va_list`, one 8-byte slot each, and the
/// assignments, which are written once the input has been read. The guest
/// cannot observe the difference: it is not running while the service is.
struct Deferred<'m> {
    memory: &'m GuestMemory,
    next: u64,
    stores: Vec<(u64, Vec<u8>)>,
}

impl Target for Deferred<'_> {
    fn argument(&mut self) -> Result<u64, MemoryError> {
        let slot = self.memory.read_u64(self.next)?;
        self.next = self.next.checked_add(8).ok_or(MemoryError::Overflow)?;
        Ok(slot)
    }

    fn store(&mut self, address: u64, bytes: Vec<u8>) {
        self.stores.push((address, bytes));
    }
}

/// One call's format and its options, checked before any input is read.
pub(super) struct Request {
    format: Vec<u8>,
    secure: bool,
}

/// What a scan left to do: the assignments to write, in order, and its
/// outcome.
pub(super) struct Pending {
    stores: Vec<(u64, Vec<u8>)>,
    outcome: Result<Scanned, ScanError>,
}

impl Request {
    /// The format string, after the option bits and the locale. A locale
    /// object is not modelled.
    pub(super) fn read(
        memory: &GuestMemory,
        options: u64,
        format: u64,
        locale: u64,
    ) -> Result<Self, ExitReason> {
        if options & !KNOWN_OPTIONS != 0 || locale != 0 {
            return Err(RUNTIME_LIMIT);
        }
        let mut text = Vec::new();
        for offset in 0..=MAX_FORMAT {
            let address = format
                .checked_add(offset)
                .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;
            match memory.read_u8(address).map_err(ExitReason::MemoryFault)? {
                0 => {
                    return Ok(Self {
                        format: text,
                        secure: options & SECURE_CRT != 0,
                    });
                }
                byte => text.push(byte),
            }
        }
        Err(RUNTIME_LIMIT)
    }

    /// Scan `source` with the arguments of the `va_list` at `arguments`.
    pub(super) fn scan(
        &self,
        memory: &GuestMemory,
        source: &mut impl Source,
        arguments: u64,
    ) -> Pending {
        let mut target = Deferred {
            memory,
            next: arguments,
            stores: Vec::new(),
        };
        let outcome = scan_source(&self.format, source, &mut target, self.secure);
        Pending {
            stores: target.stores,
            outcome,
        }
    }
}

impl Pending {
    /// Write the assignments and give the outcome. Assignments made before a
    /// fault or an unmodelled conversion are kept, as they would be on a
    /// machine where each completes in turn.
    pub(super) fn finish(self, memory: &mut GuestMemory) -> Result<Scanned, ExitReason> {
        self.write(memory).map_err(|error| match error {
            ScanError::Unsupported => RUNTIME_LIMIT,
            ScanError::Memory(error) => ExitReason::MemoryFault(error),
        })
    }

    fn write(self, memory: &mut GuestMemory) -> Result<Scanned, ScanError> {
        for (address, bytes) in self.stores {
            memory.write_bytes(address, &bytes)?;
        }
        self.outcome
    }
}

/// Read a bounded input or format string for the legacy variadic `sscanf`.
pub(super) fn scan_input_string(memory: &GuestMemory, address: u64) -> Result<Vec<u8>, ExitReason> {
    c_string(memory, address, MAX_ITEM + 1).map_err(ExitReason::MemoryFault)
}

/// Count the argument pointers the legacy variadic adapter needs. A percent
/// inside a scanset is part of the set, and suppression takes no argument.
pub(super) fn count_assignments(format: &[u8]) -> usize {
    let mut at = 0;
    let mut count = 0;
    while let Some(&byte) = format.get(at) {
        at += 1;
        if byte == b'%' {
            let Ok(spec) = parse_spec(format, &mut at) else {
                break;
            };
            if spec.kind != b'%' && !spec.suppress {
                count += 1;
            }
        }
    }
    count
}

/// Run the same engine for the legacy variadic `sscanf` adapter, whose
/// argument pointers have already been collected from the calling convention.
pub(super) fn scan(
    memory: &mut GuestMemory,
    input: Vec<u8>,
    format: &[u8],
    slot: impl FnMut() -> Result<u64, MemoryError>,
) -> Result<i32, ScanError> {
    struct VariadicTarget<F> {
        slot: F,
        stores: Vec<(u64, Vec<u8>)>,
    }

    impl<F: FnMut() -> Result<u64, MemoryError>> Target for VariadicTarget<F> {
        fn argument(&mut self) -> Result<u64, MemoryError> {
            (self.slot)()
        }

        fn store(&mut self, address: u64, bytes: Vec<u8>) {
            self.stores.push((address, bytes));
        }
    }

    let mut source = Bytes {
        bytes: &input,
        at: 0,
        text: false,
    };
    let mut target = VariadicTarget {
        slot,
        stores: Vec::new(),
    };
    let outcome = scan_source(format, &mut source, &mut target, false);
    let pending = Pending {
        stores: target.stores,
        outcome,
    };
    Ok(pending.write(memory)?.result)
}

/// `__stdio_common_vsscanf`: scan the string at `buffer`, at most `count`
#[allow(clippy::too_many_arguments)]
pub(super) fn scan_wide_string(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    if buffer == 0 || format == 0 {
        return Ok(Err(Failed(EOF, EINVAL)));
    }

    if options & !(SECURE_CRT | LEGACY_WIDE_SPECIFIERS) != 0 || locale != 0 {
        return Err(RUNTIME_LIMIT);
    }

    let mut text = Vec::new();
    let mut terminated = false;

    for offset in 0..=MAX_FORMAT {
        let address = format
            .checked_add(offset * 2)
            .ok_or(ExitReason::MemoryFault(MemoryError::Overflow))?;

        let unit = memory.read_u16(address).map_err(ExitReason::MemoryFault)?;

        if unit == 0 {
            terminated = true;
            break;
        }

        if unit > 127 {
            return Err(RUNTIME_LIMIT);
        }

        text.push(unit as u8);
    }

    if !terminated {
        return Err(RUNTIME_LIMIT);
    }

    // Only conversions whose destination layout is independent
    // of the narrow or wide input character type are supported.
    let mut at = 0;
    while at < text.len() {
        let ch = text[at];
        at += 1;

        if ch == b'%' {
            let spec = parse_spec(&text, &mut at).map_err(|_| RUNTIME_LIMIT)?;

            if !matches!(
                spec.kind,
                b'%' | b'd'
                    | b'i'
                    | b'o'
                    | b'u'
                    | b'x'
                    | b'X'
                    | b'f'
                    | b'F'
                    | b'e'
                    | b'E'
                    | b'g'
                    | b'G'
                    | b'a'
                    | b'A'
                    | b'p'
                    | b'n'
            ) {
                return Err(RUNTIME_LIMIT);
            }
        }
    }

    struct WideString<'m> {
        memory: &'m GuestMemory,
        address: u64,
        at: u64,
        limit: u64,
    }

    impl Source for WideString<'_> {
        fn peek(&mut self) -> Result<Option<u8>, MemoryError> {
            if self.at == self.limit {
                return Ok(None);
            }

            let address = self
                .address
                .checked_add(self.at * 2)
                .ok_or(MemoryError::Overflow)?;

            match self.memory.read_u16(address)? {
                0 => {
                    self.limit = self.at;
                    Ok(None)
                }
                unit if unit <= 127 => Ok(Some(unit as u8)),
                // Non-ASCII input cannot match the supported
                // ASCII numeric conversions or format literals.
                _ => Ok(Some(0xFF)),
            }
        }

        fn take(&mut self) {
            self.at += 1;
        }
    }

    let request = Request {
        format: text,
        secure: options & SECURE_CRT != 0,
    };

    let shared: &GuestMemory = memory;

    let mut source = WideString {
        memory: shared,
        address: buffer,
        at: 0,
        limit: if count == u64::MAX {
            MAX_STRING_INPUT + 1
        } else {
            count.min(MAX_STRING_INPUT)
        },
    };

    let pending = request.scan(shared, &mut source, arguments);
    Ok(Ok(pending.finish(memory)?.result))
}

/// characters; mingw-w64's `sscanf` passes `SIZE_MAX`. A null buffer or
/// format returns `EOF` with `EINVAL`, as Microsoft's `sscanf_s` page says
/// for when execution continues after the invalid parameter handler.
pub(super) fn scan_string(
    memory: &mut GuestMemory,
    options: u64,
    buffer: u64,
    count: u64,
    format: u64,
    locale: u64,
    arguments: u64,
) -> Outcome<i32> {
    if buffer == 0 || format == 0 {
        return Ok(Err(Failed(EOF, EINVAL)));
    }
    let request = Request::read(memory, options, format, locale)?;
    let shared: &GuestMemory = memory;
    let mut source = GuestString {
        memory: shared,
        address: buffer,
        at: 0,
        limit: if count == u64::MAX {
            MAX_STRING_INPUT + 1
        } else {
            count.min(MAX_STRING_INPUT)
        },
    };
    let pending = request.scan(shared, &mut source, arguments);
    Ok(Ok(pending.finish(memory)?.result))
}
