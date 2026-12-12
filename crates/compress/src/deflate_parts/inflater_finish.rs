impl Inflater {
    fn end_of_deflate(&mut self) -> State {
        match self.container {
            Container::Raw => {
                self.align();
                State::Done
            }
            _ => {
                self.align();
                State::Trailer
            }
        }
    }

    fn reset_member(&mut self) {
        self.adler = 1;
        self.crc = 0;
        self.member_out = 0;
    }

    fn check_trailer(&mut self) -> Step<()> {
        match self.container {
            Container::Raw => Ok(()),
            Container::Zlib => {
                let mut stored = 0u32;
                for _ in 0..4 {
                    stored = (stored << 8) | u32::from(self.take_byte()?);
                }
                if stored != self.adler {
                    return Err(Stop::Fail(CompressError::CrcMismatch));
                }
                Ok(())
            }
            Container::Gzip => {
                let mut crc = 0u32;
                let mut size = 0u32;
                for shift in 0..4 {
                    crc |= u32::from(self.take_byte()?) << (8 * shift);
                }
                for shift in 0..4 {
                    size |= u32::from(self.take_byte()?) << (8 * shift);
                }
                if crc != self.crc || u64::from(size) != self.member_out & 0xffff_ffff {
                    return Err(Stop::Fail(CompressError::CrcMismatch));
                }
                Ok(())
            }
        }
    }

    /// Feed more compressed bytes; decoded bytes are appended to `out`.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        self.input.extend_from_slice(data);
        let result = self.run(out);
        // Drop fully consumed bytes, keeping the partial byte.
        let consumed = self.position / 8;
        if consumed == self.input.len() {
            self.input.clear();
        } else {
            self.input.drain(..consumed);
        }
        self.position -= consumed * 8;
        match result {
            Ok(()) | Err(Stop::NeedInput) => Ok(()),
            Err(Stop::Fail(error)) => {
                self.state = State::Done;
                self.input.clear();
                self.position = 0;
                Err(error)
            }
        }
    }

    /// Declare the end of input: errors with `Truncated` unless the stream
    /// ended cleanly.
    pub fn finish(&mut self) -> Result<()> {
        if self.is_complete() {
            Ok(())
        } else {
            Err(CompressError::Truncated)
        }
    }
}
