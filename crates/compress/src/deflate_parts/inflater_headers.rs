impl Inflater {
    fn parse_gzip_header(&mut self) -> Step<()> {
        // Members start byte-aligned, so the header's raw bytes are exactly
        // the input between the starting and current positions.
        let start = self.position / 8;
        if self.take_byte()? != 0x1f || self.take_byte()? != 0x8b || self.take_byte()? != 8 {
            return corrupt();
        }
        let flags = self.take_byte()?;
        if flags & 0xe0 != 0 {
            return corrupt();
        }
        let mut modified = 0u32;
        for shift in 0..4 {
            modified |= u32::from(self.take_byte()?) << (8 * shift);
        }
        let extra_flags = self.take_byte()?;
        let os = self.take_byte()?;
        let mut header = GzipHeader {
            modified,
            os,
            extra_flags,
            text: flags & 1 != 0,
            header_crc: flags & 2 != 0,
            ..GzipHeader::default()
        };
        if flags & 4 != 0 {
            let low = usize::from(self.take_byte()?);
            let len = low | usize::from(self.take_byte()?) << 8;
            let mut extra = Vec::with_capacity(len);
            for _ in 0..len {
                extra.push(self.take_byte()?);
            }
            header.extra = Some(extra);
        }
        for (flag, name) in [(8u8, true), (16u8, false)] {
            if flags & flag == 0 {
                continue;
            }
            let mut text = Vec::new();
            loop {
                let value = self.take_byte()?;
                if value == 0 {
                    break;
                }
                text.push(value);
                if text.len() > 1 << 20 {
                    return corrupt();
                }
            }
            if name {
                header.name = Some(text);
            } else {
                header.comment = Some(text);
            }
        }
        if flags & 2 != 0 {
            let expected = crc32_update(0, &self.input[start..self.position / 8]) as u16;
            let low = u16::from(self.take_byte()?);
            let stored = low | u16::from(self.take_byte()?) << 8;
            if stored != expected {
                return Err(Stop::Fail(CompressError::CrcMismatch));
            }
        }
        self.members.push(header);
        Ok(())
    }

    fn parse_dynamic(&mut self) -> Step<(Table, Table)> {
        let hlit = self.take(5)? as usize + 257;
        let hdist = self.take(5)? as usize + 1;
        let hclen = self.take(4)? as usize + 4;
        if hlit > 286 || hdist > 30 {
            return corrupt();
        }
        let mut code_lengths = [0u8; 19];
        for &symbol in &CODE_LENGTH_ORDER[..hclen] {
            code_lengths[symbol] = self.take(3)? as u8;
        }
        let code_table = Table::build(&code_lengths, false)?;
        let mut lengths = vec![0u8; hlit + hdist];
        let mut index = 0;
        while index < lengths.len() {
            let symbol = self.decode_symbol(&code_table)?;
            match symbol {
                0..=15 => {
                    lengths[index] = symbol as u8;
                    index += 1;
                }
                16 => {
                    if index == 0 {
                        return corrupt();
                    }
                    let repeat = 3 + self.take(2)? as usize;
                    let value = lengths[index - 1];
                    if index + repeat > lengths.len() {
                        return corrupt();
                    }
                    lengths[index..index + repeat].fill(value);
                    index += repeat;
                }
                17 | 18 => {
                    let repeat = if symbol == 17 {
                        3 + self.take(3)? as usize
                    } else {
                        11 + self.take(7)? as usize
                    };
                    if index + repeat > lengths.len() {
                        return corrupt();
                    }
                    index += repeat;
                }
                _ => return corrupt(),
            }
        }
        if lengths[END_OF_BLOCK] == 0 {
            return corrupt();
        }
        let literal = Table::build(&lengths[..hlit], true)?;
        let distance = Table::build(&lengths[hlit..], true)?;
        Ok((literal, distance))
    }
}
