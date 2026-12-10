impl Deflater {
    fn write_dynamic_header(&mut self, plan: &DynamicPlan) {
        self.sink.put((plan.hlit - 257) as u32, 5);
        self.sink.put((plan.hdist - 1) as u32, 5);
        self.sink.put((plan.hclen - 4) as u32, 4);
        for &symbol in &CODE_LENGTH_ORDER[..plan.hclen] {
            self.sink.put(u32::from(plan.code_lengths[symbol]), 3);
        }
        let codes = canonical_codes(&plan.code_lengths);
        for item in &plan.rle {
            match item {
                Rle::Literal(value) => {
                    let symbol = usize::from(*value);
                    let len = u32::from(plan.code_lengths[symbol]);
                    self.sink
                        .put(reverse_bits(u32::from(codes[symbol]), len), len);
                }
                Rle::Repeat {
                    symbol,
                    bits,
                    value,
                } => {
                    let symbol = usize::from(*symbol);
                    let len = u32::from(plan.code_lengths[symbol]);
                    self.sink
                        .put(reverse_bits(u32::from(codes[symbol]), len), len);
                    self.sink.put(*value, *bits);
                }
            }
        }
    }

    fn write_tokens(&mut self, tokens: &[Token], literal_lengths: &[u8], distance_lengths: &[u8]) {
        let literal_codes = canonical_codes(literal_lengths);
        let distance_codes = canonical_codes(distance_lengths);
        let put_literal = |sink: &mut BitSink, symbol: usize| {
            let len = u32::from(literal_lengths[symbol]);
            sink.put(reverse_bits(u32::from(literal_codes[symbol]), len), len);
        };
        for token in tokens {
            if token.length == 0 {
                put_literal(&mut self.sink, usize::from(token.value));
            } else {
                let symbol = length_symbol(usize::from(token.length));
                put_literal(&mut self.sink, 257 + symbol);
                self.sink.put(
                    u32::from(token.length - LENGTH_BASE[symbol]),
                    u32::from(LENGTH_EXTRA[symbol]),
                );
                let dsymbol = distance_symbol(usize::from(token.value));
                let len = u32::from(distance_lengths[dsymbol]);
                self.sink
                    .put(reverse_bits(u32::from(distance_codes[dsymbol]), len), len);
                self.sink.put(
                    u32::from(token.value - DIST_BASE[dsymbol]),
                    u32::from(DIST_EXTRA[dsymbol]),
                );
            }
        }
        put_literal(&mut self.sink, END_OF_BLOCK);
    }

    fn write_stored(&mut self, raw: &[u8], last: bool) {
        let mut chunks: Vec<&[u8]> = raw.chunks(0xffff).collect();
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        let count = chunks.len();
        for (index, chunk) in chunks.into_iter().enumerate() {
            self.sink.put(u32::from(last && index + 1 == count), 1);
            self.sink.put(0, 2);
            self.sink.align();
            let len = chunk.len() as u16;
            self.sink.bytes.extend_from_slice(&len.to_le_bytes());
            self.sink.bytes.extend_from_slice(&(!len).to_le_bytes());
            self.sink.bytes.extend_from_slice(chunk);
        }
    }

    /// Write one block covering `raw`, choosing the cheapest representation.
    fn write_block(&mut self, tokens: &[Token], raw: &[u8], last: bool) {
        if self.level == 0 {
            self.write_stored(raw, last);
            return;
        }
        let stats = frequencies(tokens);
        let fixed_literals = fixed_literal_lengths();
        let fixed_distances = [5u8; 30];
        let fixed_bits = 3
            + weighted_bits(&stats.literal, &fixed_literals[..286])
            + weighted_bits(&stats.distance, &fixed_distances)
            + stats.extra_bits;
        let plan = plan_dynamic(&stats);
        let dynamic_bits = plan.as_ref().map_or(u64::MAX, |plan| {
            3 + plan.header_bits
                + weighted_bits(&stats.literal, &plan.literal_lengths)
                + weighted_bits(&stats.distance, &plan.distance_lengths)
                + stats.extra_bits
        });
        let stored_bits =
            raw.chunks(0xffff).count().max(1) as u64 * (3 + 7 + 32) + raw.len() as u64 * 8;
        if stored_bits < fixed_bits.min(dynamic_bits) {
            self.write_stored(raw, last);
        } else if let Some(plan) = plan.filter(|_| dynamic_bits < fixed_bits) {
            self.sink.put(u32::from(last), 1);
            self.sink.put(2, 2);
            self.write_dynamic_header(&plan);
            self.write_tokens(tokens, &plan.literal_lengths, &plan.distance_lengths);
        } else {
            self.sink.put(u32::from(last), 1);
            self.sink.put(1, 2);
            // The canonical codes depend on all 288 lengths, including the
            // two reserved symbols that are never emitted.
            self.write_tokens(tokens, &fixed_literals, &fixed_distances);
        }
    }

    /// Compress `chunk` (the next input bytes) against the stored history.
    fn compress_chunk(&mut self, chunk: &[u8], last: bool) {
        let mut buffer = std::mem::take(&mut self.history);
        let start = buffer.len();
        buffer.extend_from_slice(chunk);
        let tokens = if self.level == 0 {
            Vec::new()
        } else {
            Matcher::new(&buffer, effort(self.level)).tokenize(start)
        };
        if self.level == 0 {
            self.write_block(&[], chunk, last);
        } else if tokens.is_empty() {
            // Only an empty final chunk gets here: an empty fixed block.
            self.write_block(&[], &[], last);
        } else {
            let mut raw_at = start;
            let mut blocks = tokens.chunks(BLOCK_TOKENS).peekable();
            while let Some(block) = blocks.next() {
                let span: usize = block
                    .iter()
                    .map(|t| {
                        if t.length == 0 {
                            1
                        } else {
                            usize::from(t.length)
                        }
                    })
                    .sum();
                let raw = buffer[raw_at..raw_at + span].to_vec();
                self.write_block(block, &raw, last && blocks.peek().is_none());
                raw_at += span;
            }
        }
        let keep = buffer.len().saturating_sub(WINDOW);
        self.history = buffer[keep..].to_vec();
    }
}
