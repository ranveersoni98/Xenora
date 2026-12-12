impl Inflater {
    /// Decode symbols until the block ends or input runs out. Returns whether
    /// the block ended.
    fn decode_codes(&mut self, literal: &Table, distance: &Table, out: &mut Vec<u8>) -> Step<bool> {
        loop {
            let checkpoint = self.position;
            let result = self.decode_one(literal, distance, out);
            match result {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(Stop::NeedInput) => {
                    self.position = checkpoint;
                    return Err(Stop::NeedInput);
                }
                Err(other) => return Err(other),
            }
        }
    }

    fn decode_one(&mut self, literal: &Table, distance: &Table, out: &mut Vec<u8>) -> Step<bool> {
        let symbol = usize::from(self.decode_symbol(literal)?);
        match symbol {
            0..=255 => {
                self.account(1)?;
                self.push_byte(out, symbol as u8);
                Ok(false)
            }
            END_OF_BLOCK => Ok(true),
            257..=285 => {
                let index = symbol - 257;
                let length = usize::from(LENGTH_BASE[index])
                    + self.take(u32::from(LENGTH_EXTRA[index]))? as usize;
                let dsymbol = usize::from(self.decode_symbol(distance)?);
                if dsymbol >= DIST_BASE.len() {
                    return corrupt();
                }
                let dist = usize::from(DIST_BASE[dsymbol])
                    + self.take(u32::from(DIST_EXTRA[dsymbol]))? as usize;
                if dist > self.filled {
                    return corrupt();
                }
                self.account(length)?;
                self.push_match(out, dist, length);
                Ok(false)
            }
            _ => corrupt(),
        }
    }

    fn hash_output(&mut self, out: &[u8], from: usize) {
        match self.container {
            Container::Raw => {}
            Container::Zlib => self.adler = adler32_update(self.adler, &out[from..]),
            Container::Gzip => self.crc = crc32_update(self.crc, &out[from..]),
        }
    }

    fn run(&mut self, out: &mut Vec<u8>) -> Step<()> {
        let mut hashed = out.len();
        let result = self.run_states(out, &mut hashed);
        // Everything produced so far has been hashed before any trailer check
        // consumed it; hash the remainder for the next trailer.
        self.hash_output(out, hashed);
        result
    }

    fn run_states(&mut self, out: &mut Vec<u8>, hashed: &mut usize) -> Step<()> {
        loop {
            let state = std::mem::replace(&mut self.state, State::Done);
            let checkpoint = self.position;
            match state {
                State::Header => match self.parse_header() {
                    Ok(()) => self.state = State::BlockHeader,
                    Err(Stop::NeedInput) => {
                        self.position = checkpoint;
                        self.state = State::Header;
                        return Err(Stop::NeedInput);
                    }
                    Err(other) => return Err(other),
                },
                State::BlockHeader => {
                    let header = (|| -> Step<State> {
                        let last = self.take(1)? == 1;
                        match self.take(2)? {
                            0 => {
                                self.align();
                                let len = self.take(16)? as usize;
                                let nlen = self.take(16)? as usize;
                                if len ^ nlen != 0xffff {
                                    return corrupt();
                                }
                                Ok(State::Stored {
                                    remaining: len,
                                    last,
                                })
                            }
                            1 => {
                                // Codes 30 and 31 exist in the fixed code but
                                // are rejected when decoded. The fixed pair
                                // is built once per process and shared.
                                static FIXED_LITERAL: std::sync::OnceLock<Table> =
                                    std::sync::OnceLock::new();
                                static FIXED_DISTANCE: std::sync::OnceLock<Table> =
                                    std::sync::OnceLock::new();
                                let literal = FIXED_LITERAL
                                    .get_or_init(|| {
                                        Table::build(&fixed_literal_lengths(), false)
                                            .ok()
                                            .unwrap()
                                    })
                                    .clone();
                                let distance = FIXED_DISTANCE
                                    .get_or_init(|| {
                                        Table::build(&[5u8; 32], false).ok().unwrap()
                                    })
                                    .clone();
                                Ok(State::Codes {
                                    literal,
                                    distance,
                                    last,
                                })
                            }
                            2 => {
                                let (literal, distance) = self.parse_dynamic()?;
                                Ok(State::Codes {
                                    literal,
                                    distance,
                                    last,
                                })
                            }
                            _ => corrupt(),
                        }
                    })();
                    match header {
                        Ok(next) => self.state = next,
                        Err(Stop::NeedInput) => {
                            self.position = checkpoint;
                            self.state = State::BlockHeader;
                            return Err(Stop::NeedInput);
                        }
                        Err(other) => return Err(other),
                    }
                }
                State::Stored { remaining, last } => {
                    let bytes = self.available() / 8;
                    let take = remaining.min(bytes);
                    self.account(take)?;
                    if self.position.is_multiple_of(8) {
                        // Stored blocks are byte-aligned: copy the run
                        // straight into the output and the ring window.
                        let start = self.position / 8;
                        let chunk = &self.input[start..start + take];
                        let first = take.min(WINDOW - self.window_at);
                        self.window[self.window_at..self.window_at + first]
                            .copy_from_slice(&chunk[..first]);
                        if take > first {
                            self.window[..take - first].copy_from_slice(&chunk[first..]);
                        }
                        out.extend_from_slice(chunk);
                        self.window_at = (self.window_at + take) & (WINDOW - 1);
                        self.filled = (self.filled + take).min(WINDOW);
                        self.position += take * 8;
                    } else {
                        for _ in 0..take {
                            let byte = self.take_byte()?;
                            self.push_byte(out, byte);
                        }
                    }
                    if take < remaining {
                        self.state = State::Stored {
                            remaining: remaining - take,
                            last,
                        };
                        return Err(Stop::NeedInput);
                    }
                    self.state = if last {
                        self.end_of_deflate()
                    } else {
                        State::BlockHeader
                    };
                }
                State::Codes {
                    literal,
                    distance,
                    last,
                } => match self.decode_codes(&literal, &distance, out) {
                    Ok(_) => {
                        self.state = if last {
                            self.end_of_deflate()
                        } else {
                            State::BlockHeader
                        };
                    }
                    Err(Stop::NeedInput) => {
                        self.state = State::Codes {
                            literal,
                            distance,
                            last,
                        };
                        return Err(Stop::NeedInput);
                    }
                    Err(other) => return Err(other),
                },
                State::Trailer => {
                    self.hash_output(out, *hashed);
                    *hashed = out.len();
                    let result = self.check_trailer();
                    match result {
                        Ok(()) => {
                            self.members_done += 1;
                            self.member_ends.push(self.total_out);
                            self.reset_member();
                            self.state = if self.container == Container::Gzip {
                                State::Boundary
                            } else {
                                State::Done
                            };
                        }
                        Err(Stop::NeedInput) => {
                            self.position = checkpoint;
                            self.state = State::Trailer;
                            return Err(Stop::NeedInput);
                        }
                        Err(other) => return Err(other),
                    }
                }
                State::Boundary => {
                    let rest = &self.input[self.position / 8..];
                    if rest.is_empty() || rest.iter().all(|&b| b == 0) {
                        self.state = State::Boundary;
                        return Ok(());
                    }
                    if rest.len() < 2 {
                        self.state = State::Boundary;
                        return Err(Stop::NeedInput);
                    }
                    if rest[0] != 0x1f || rest[1] != 0x8b {
                        return corrupt();
                    }
                    self.state = State::Header;
                }
                State::Done => {
                    self.state = State::Done;
                    return Ok(());
                }
            }
        }
    }
}
