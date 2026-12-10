impl Deflater {
    /// `level` 0 stores, 1 is fastest and 9 searches hardest.
    pub fn new(level: u8, container: Container) -> Result<Self> {
        if level > 9 {
            return Err(CompressError::Unsupported);
        }
        Ok(Self {
            level,
            container,
            sink: BitSink {
                bytes: Vec::new(),
                accumulator: 0,
                count: 0,
            },
            history: Vec::new(),
            pending: Vec::new(),
            started: false,
            finished: false,
            adler: 1,
            crc: 0,
            total_in: 0,
            header: GzipHeader::default(),
            dictionary_id: None,
        })
    }

    /// Prime the window with `dictionary`. For zlib framing the header carries
    /// the dictionary's Adler-32. Must be called before any data is written.
    pub fn with_dictionary(mut self, dictionary: &[u8]) -> Result<Self> {
        if self.started || self.total_in != 0 || self.container == Container::Gzip {
            return Err(CompressError::Unsupported);
        }
        let keep = dictionary.len().saturating_sub(WINDOW);
        self.history = dictionary[keep..].to_vec();
        if self.container == Container::Zlib {
            self.dictionary_id = Some(adler32(dictionary));
        }
        Ok(self)
    }

    /// Set the gzip member header. Must be called before any data is written.
    pub fn with_gzip_header(mut self, header: GzipHeader) -> Result<Self> {
        let has_nul = |field: &Option<Vec<u8>>| field.as_ref().is_some_and(|b| b.contains(&0));
        if self.started
            || self.container != Container::Gzip
            || has_nul(&header.name)
            || has_nul(&header.comment)
            || header.extra.as_ref().is_some_and(|b| b.len() > 0xffff)
        {
            return Err(CompressError::Unsupported);
        }
        self.header = header;
        Ok(self)
    }

    fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        match self.container {
            Container::Raw => {}
            Container::Zlib => {
                let flevel = match self.level {
                    0 | 1 => 0u16,
                    2..=5 => 1,
                    6 => 2,
                    _ => 3,
                };
                let mut flg = (flevel << 6) | (u16::from(self.dictionary_id.is_some()) << 5);
                let cmf = 0x78u16;
                flg += 31 - (cmf * 256 + flg) % 31;
                self.sink.bytes.push(cmf as u8);
                self.sink.bytes.push(flg as u8);
                if let Some(id) = self.dictionary_id {
                    self.sink.bytes.extend_from_slice(&id.to_be_bytes());
                }
            }
            Container::Gzip => {
                let header = &self.header;
                let mut flags = 0u8;
                flags |= u8::from(header.text);
                flags |= u8::from(header.header_crc) << 1;
                flags |= u8::from(header.extra.is_some()) << 2;
                flags |= u8::from(header.name.is_some()) << 3;
                flags |= u8::from(header.comment.is_some()) << 4;
                let xfl = match self.level {
                    9 => 2,
                    1 => 4,
                    _ => 0,
                };
                let mut bytes = vec![0x1f, 0x8b, 8, flags];
                bytes.extend_from_slice(&header.modified.to_le_bytes());
                bytes.push(xfl);
                bytes.push(header.os);
                if let Some(extra) = &header.extra {
                    bytes.extend_from_slice(&(extra.len() as u16).to_le_bytes());
                    bytes.extend_from_slice(extra);
                }
                for text in [&header.name, &header.comment].into_iter().flatten() {
                    bytes.extend_from_slice(text);
                    bytes.push(0);
                }
                if header.header_crc {
                    let crc = crc32_update(0, &bytes) as u16;
                    bytes.extend_from_slice(&crc.to_le_bytes());
                }
                self.sink.bytes.extend_from_slice(&bytes);
            }
        }
    }
}
