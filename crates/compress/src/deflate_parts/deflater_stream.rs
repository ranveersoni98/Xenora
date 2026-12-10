impl Deflater {
    fn drain(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.sink.bytes);
    }

    /// Append `data` to the stream. Compressed bytes are appended to `out` as
    /// soon as a full chunk has been gathered.
    pub fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if self.finished {
            return Err(CompressError::Unsupported);
        }
        self.start();
        match self.container {
            Container::Raw => {}
            Container::Zlib => self.adler = adler32_update(self.adler, data),
            Container::Gzip => self.crc = crc32_update(self.crc, data),
        }
        self.total_in += data.len() as u64;
        self.pending.extend_from_slice(data);
        while self.pending.len() >= CHUNK {
            let chunk: Vec<u8> = self.pending.drain(..CHUNK).collect();
            self.compress_chunk(&chunk, false);
        }
        self.drain(out);
        Ok(())
    }

    /// Z_SYNC_FLUSH: compress everything pending and end on a byte boundary
    /// with an empty stored block, so a decoder can emit all data so far.
    pub fn flush(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if self.finished {
            return Err(CompressError::Unsupported);
        }
        self.start();
        if !self.pending.is_empty() {
            let chunk = std::mem::take(&mut self.pending);
            self.compress_chunk(&chunk, false);
        }
        self.write_stored(&[], false);
        self.drain(out);
        Ok(())
    }

    /// Finish the stream and append the trailer.
    pub fn finish(mut self, out: &mut Vec<u8>) -> Result<()> {
        self.start();
        let chunk = std::mem::take(&mut self.pending);
        self.compress_chunk(&chunk, true);
        self.sink.align();
        match self.container {
            Container::Raw => {}
            Container::Zlib => self.sink.bytes.extend_from_slice(&self.adler.to_be_bytes()),
            Container::Gzip => {
                self.sink.bytes.extend_from_slice(&self.crc.to_le_bytes());
                self.sink
                    .bytes
                    .extend_from_slice(&(self.total_in as u32).to_le_bytes());
            }
        }
        self.finished = true;
        self.drain(out);
        Ok(())
    }
}
