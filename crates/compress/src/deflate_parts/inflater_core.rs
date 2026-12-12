impl Inflater {
    pub fn new(container: Container, max_output: usize) -> Self {
        Self {
            container,
            max_output,
            input: Vec::new(),
            position: 0,
            state: match container {
                Container::Raw => State::BlockHeader,
                _ => State::Header,
            },
            window: vec![0; WINDOW],
            window_at: 0,
            filled: 0,
            total_out: 0,
            member_out: 0,
            adler: 1,
            crc: 0,
            dictionary: Vec::new(),
            members: Vec::new(),
            members_done: 0,
            member_ends: Vec::new(),
        }
    }

    /// Prime the window with `dictionary` (the last 32 KiB are used). For zlib
    /// framing the stream's dictionary id must match its Adler-32.
    pub fn with_dictionary(mut self, dictionary: &[u8]) -> Self {
        let keep = dictionary.len().saturating_sub(WINDOW);
        self.dictionary = dictionary.to_vec();
        for &byte in &dictionary[keep..] {
            self.window[self.window_at] = byte;
            self.window_at = (self.window_at + 1) & (WINDOW - 1);
            self.filled = (self.filled + 1).min(WINDOW);
        }
        self
    }

    /// Headers of the gzip members whose header has been parsed so far.
    pub fn gzip_members(&self) -> &[GzipHeader] {
        &self.members
    }

    /// Whether the stream (all gzip members, if any) ended cleanly.
    pub fn is_complete(&self) -> bool {
        match self.state {
            State::Done => true,
            State::Boundary => self.members_done > 0 && self.input_is_padding(),
            _ => false,
        }
    }

    /// Input bytes that follow the end of a raw or zlib stream.
    pub fn unused_input(&self) -> &[u8] {
        match self.state {
            State::Done => &self.input[self.position.div_ceil(8)..],
            _ => &[],
        }
    }

    fn input_is_padding(&self) -> bool {
        self.input[self.position / 8..].iter().all(|&b| b == 0)
    }

    fn available(&self) -> usize {
        self.input.len() * 8 - self.position
    }

    fn peek(&self, count: u32) -> u32 {
        let byte = self.position >> 3;
        let mut accumulator = 0u64;
        for index in 0..5 {
            accumulator |=
                u64::from(self.input.get(byte + index).copied().unwrap_or(0)) << (8 * index);
        }
        ((accumulator >> (self.position & 7)) & ((1u64 << count) - 1)) as u32
    }

    fn take(&mut self, count: u32) -> Step<u32> {
        if (count as usize) > self.available() {
            return Err(Stop::NeedInput);
        }
        let value = self.peek(count);
        self.position += count as usize;
        Ok(value)
    }

    fn take_byte(&mut self) -> Step<u8> {
        self.take(8).map(|value| value as u8)
    }

    fn align(&mut self) {
        self.position = (self.position + 7) & !7;
    }

    fn decode_symbol(&mut self, table: &Table) -> Step<u16> {
        let available = self.available();
        let entry = table.fast[self.peek(FAST_BITS) as usize];
        if entry != 0 {
            let len = usize::from(entry >> 9);
            if len > available {
                return Err(Stop::NeedInput);
            }
            self.position += len;
            return Ok(entry & 0x1ff);
        }
        // Canonical decoding one bit at a time for codes longer than the fast
        // table (and for invalid prefixes).
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0usize;
        for len in 1..=15usize {
            if len > available {
                return Err(Stop::NeedInput);
            }
            let bit =
                (self.input[(self.position + len - 1) >> 3] >> ((self.position + len - 1) & 7)) & 1;
            code |= u32::from(bit);
            let count = u32::from(table.counts[len]);
            if code < first + count {
                self.position += len;
                return Ok(table.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
            code <<= 1;
        }
        corrupt()
    }

    fn push_byte(&mut self, out: &mut Vec<u8>, byte: u8) {
        out.push(byte);
        self.window[self.window_at] = byte;
        self.window_at = (self.window_at + 1) & (WINDOW - 1);
        self.filled = (self.filled + 1).min(WINDOW);
    }

    /// Append a whole slice to the output and the ring window in bulk.
    /// `bytes` must not borrow `out` or `self.window`.
    fn push_slice(&mut self, out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(bytes);
        let first = bytes.len().min(WINDOW - self.window_at);
        self.window[self.window_at..self.window_at + first].copy_from_slice(&bytes[..first]);
        if bytes.len() > first {
            self.window[..bytes.len() - first].copy_from_slice(&bytes[first..]);
        }
        self.window_at = (self.window_at + bytes.len()) & (WINDOW - 1);
        self.filled = (self.filled + bytes.len()).min(WINDOW);
    }

    /// Append one back-reference match. The first `dist` bytes come from
    /// the pre-existing window history (a ring segment of at most two
    /// runs); any remainder repeats that pattern with period `dist`.
    fn push_match(&mut self, out: &mut Vec<u8>, dist: usize, length: usize) {
        let mut staged = [0u8; MAX_MATCH];
        let start = (self.window_at + WINDOW - dist) & (WINDOW - 1);
        let first = length.min(dist);
        let segment = first.min(WINDOW - start);
        staged[..segment].copy_from_slice(&self.window[start..start + segment]);
        if first > segment {
            staged[segment..first].copy_from_slice(&self.window[..first - segment]);
        }
        for index in first..length {
            staged[index] = staged[index - dist];
        }
        self.push_slice(out, &staged[..length]);
    }

    fn account(&mut self, count: usize) -> Step<()> {
        self.total_out += count as u64;
        self.member_out += count as u64;
        if self.total_out > self.max_output as u64 {
            return Err(Stop::Fail(CompressError::OutputTooLarge));
        }
        Ok(())
    }

    fn parse_header(&mut self) -> Step<()> {
        match self.container {
            Container::Raw => Ok(()),
            Container::Zlib => {
                let cmf = self.take_byte()?;
                let flg = self.take_byte()?;
                if cmf & 0x0f != 8
                    || cmf >> 4 > 7
                    || (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0
                {
                    return corrupt();
                }
                if flg & 0x20 != 0 {
                    let mut id = 0u32;
                    for _ in 0..4 {
                        id = (id << 8) | u32::from(self.take_byte()?);
                    }
                    if self.dictionary.is_empty() {
                        return Err(Stop::Fail(CompressError::Unsupported));
                    }
                    if adler32(&self.dictionary) != id {
                        return corrupt();
                    }
                }
                Ok(())
            }
            Container::Gzip => self.parse_gzip_header(),
        }
    }
}
