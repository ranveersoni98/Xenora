// BCPack decoding for DirectStorage requests (options bits 1-4).
//
// BCPack is the console's lossless packing of BC1/BC3-BC7 block streams.
// A packed stream carries no header and no block count: it is 12 or 16
// interleaved rANS lanes. Each lane is a sequence of fragments (a header
// byte, a one- or two-byte payload length, then the payload bytes). The
// header byte selects one of 128 static models (the top two bits shrink
// the lane's alphabet group, a middle bit marks a long fragment, another
// resets the rANS state at the fragment's end) and the low nibble picks
// the model within the group. Lanes step in a fixed schedule (at most
// eight input bytes are taken per round) and together deliver one record
// of symbols per block. A record holds two back references (to one of
// the previous 256 decoded blocks, or into a per-format dictionary of
// 255 blocks for the blocks before the first) plus zigzag residuals of
// the endpoints and indices against those references, which are then
// reassembled into the public BC block bit layouts.
//
// The constant tables below (model frequencies, index rank tables, the
// BC7 control-code table and the per-format dictionaries) are constants
// of the format itself, stored beside this file in `bcpack-tables.bin`
// in the layout `bc_table_parse` documents. The decoder logic here is
// Xenora's own scalar implementation of that format.

const BC_TABLE_BYTES: &[u8] = include_bytes!("bcpack-tables.bin");

const BC_MODELS: usize = 128;
const BC_BUCKETS: usize = 9;
const BC_HISTORY: usize = 256;
const BC_DICT: usize = 255;
const BC_LOW: u32 = 1 << 24;
const BC_ROUND_BYTES: usize = 8;
/// Blocks decoded per chunk. The lane pass fills a reusable records
/// buffer of at most this many blocks and those blocks are rebuilt
/// before the next chunk's lanes start, so the records allocation is
/// bounded by one chunk (16384 blocks * 32 records bytes = 512 KiB for
/// the paired formats) instead of the whole stream.
const BC_CHUNK_BLOCKS: usize = 16384;
/// Output size at or above which multi-chunk decode is pipelined (see
/// `bc_decode_pipelined`): below it the synchronous path runs and no
/// thread is spawned.
const BC_PIPELINE_MIN_BYTES: usize = 256 * 1024;

const BC_TABLE_SIZE: usize = BC_MODELS * BC_BUCKETS * 2
    + 256
    + 64
    + 256
    + 64
    + 64
    + 512 * 2
    + BC_DICT * (22 + 40 + 18 + 36 + 58 + 116);

#[derive(Clone, Copy, Default)]
struct BcPlain {
    ep: [u8; 8],
    ix: [u8; 32],
}

#[derive(Clone, Copy, Default)]
struct Bc6Ep {
    e: [[u16; 3]; 4],
}

#[derive(Clone, Copy, Default)]
struct Bc6Ix {
    mode: u8,
    ix: [i16; 16],
}

#[derive(Clone, Copy, Default)]
struct Bc7Ep {
    ctrl: u16,
    rows: [[u16; 8]; 3],
}

#[derive(Clone, Copy, Default)]
struct Bc7Ix {
    bits: [u8; 2],
    ix: [[i16; 16]; 2],
}

struct BcTables {
    freq: [[u32; BC_BUCKETS]; BC_MODELS],
    start: [[u32; BC_BUCKETS + 1]; BC_MODELS],
    bucket_hint: Box<[[u8; 256]; BC_MODELS]>,
    recip: [[u64; BC_BUCKETS]; BC_MODELS],
    rank1: [u8; 256],
    rank3a: [u8; 64],
    rank3c: [u8; 256],
    rank4: [u8; 64],
    rank5: [u8; 64],
    ctrl7: [u16; 512],
    bc1: Vec<BcPlain>,
    bc3: Vec<BcPlain>,
    bc4: Vec<BcPlain>,
    bc5: Vec<BcPlain>,
    bc6: Vec<(Bc6Ep, Bc6Ix)>,
    bc7: Vec<(Bc7Ep, Bc7Ix)>,
}

struct BcCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl BcCursor<'_> {
    fn take(&mut self, n: usize) -> &[u8] {
        let out = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        out
    }
    fn byte(&mut self) -> u8 {
        self.take(1)[0]
    }
    fn word(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().unwrap())
    }
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        self.take(N).try_into().unwrap()
    }
}

/// Parses the format's constant tables: 128 x 9 little-endian u16 model
/// frequencies (one per bucket; a model `16*g + shape` uses `g + 2`
/// buckets, bucket 0 holding symbol 0 and bucket `b > 0` holding
/// `2^(b-1)` symbols, and the buckets must tile 65536 slots), then the
/// rank tables (BC1 256 B, BC3 alpha 64 B and colour 256 B, BC4 64 B,
/// BC5 64 B), 512 u16 BC7 control words, then per format 255 dictionary
/// entries: BC1 (6 endpoint + 16 index bytes), BC3 (8 + 32), BC4
/// (2 + 16), BC5 (4 + 32), BC6H (endpoint mode byte, 12 u16, index mode
/// byte, 16 i16) and BC7 (control u16, 24 u16 endpoint rows, 2 width
/// bytes, 32 i16 indices).
fn bc_table_parse(bytes: &[u8]) -> Result<BcTables, ()> {
    if bytes.len() != BC_TABLE_SIZE {
        return Err(());
    }
    let mut cur = BcCursor { bytes, pos: 0 };
    let mut freq = [[0u32; BC_BUCKETS]; BC_MODELS];
    let mut start = [[0u32; BC_BUCKETS + 1]; BC_MODELS];
    let mut recip = [[0u64; BC_BUCKETS]; BC_MODELS];
    let mut bucket_hint = Box::new([[0u8; 256]; BC_MODELS]);
    for m in 0..BC_MODELS {
        for f in &mut freq[m] {
            *f = u32::from(cur.word());
        }
        let used = m / 16 + 2;
        let mut at = 0u32;
        for b in 0..used {
            if freq[m][b] == 0 {
                return Err(());
            }
            start[m][b] = at;
            if b > 0 {
                recip[m][b] = (1u64 << 32).div_ceil(u64::from(freq[m][b]));
            }
            at += freq[m][b] << b.saturating_sub(1);
        }
        if at != 1 << 16 {
            return Err(());
        }
        for slot in start[m][used..].iter_mut() {
            *slot = 1 << 16;
        }
        for (window, hint) in bucket_hint[m].iter_mut().enumerate() {
            let first = (window as u32) << 8;
            *hint = start[m][1..].iter().filter(|&&s| s <= first).count() as u8;
        }
    }
    let rank1 = cur.bytes();
    let rank3a = cur.bytes();
    let rank3c = cur.bytes();
    let rank4 = cur.bytes();
    let rank5 = cur.bytes();
    let mut ctrl7 = [0u16; 512];
    for c in &mut ctrl7 {
        *c = cur.word();
    }
    let read_plain = |ep_len: usize, ix_len: usize, cur: &mut BcCursor<'_>| {
        (0..BC_DICT)
            .map(|_| {
                let mut p = BcPlain::default();
                for v in &mut p.ep[..ep_len] {
                    *v = cur.byte();
                }
                for v in &mut p.ix[..ix_len] {
                    *v = cur.byte();
                }
                p
            })
            .collect::<Vec<_>>()
    };
    let bc1 = read_plain(6, 16, &mut cur);
    let bc3 = read_plain(8, 32, &mut cur);
    let bc4 = read_plain(2, 16, &mut cur);
    let bc5 = read_plain(4, 32, &mut cur);
    let bc6 = (0..BC_DICT)
        .map(|_| {
            let _endpoint_mode = cur.byte();
            let mut ep = Bc6Ep::default();
            for v in ep.e.iter_mut().flatten() {
                *v = cur.word();
            }
            let mut ix = Bc6Ix {
                mode: cur.byte(),
                ..Default::default()
            };
            for v in &mut ix.ix {
                *v = cur.word() as i16;
            }
            (ep, ix)
        })
        .collect();
    let bc7 = (0..BC_DICT)
        .map(|_| {
            let mut ep = Bc7Ep {
                ctrl: cur.word(),
                ..Default::default()
            };
            for v in ep.rows.iter_mut().flatten() {
                *v = cur.word();
            }
            let mut ix = Bc7Ix {
                bits: [cur.byte(), cur.byte()],
                ..Default::default()
            };
            for v in ix.ix.iter_mut().flatten() {
                *v = cur.word() as i16;
            }
            (ep, ix)
        })
        .collect();
    Ok(BcTables {
        freq,
        start,
        bucket_hint,
        recip,
        rank1,
        rank3a,
        rank3c,
        rank4,
        rank5,
        ctrl7,
        bc1,
        bc3,
        bc4,
        bc5,
        bc6,
        bc7,
    })
}

fn bc_builtin_tables() -> Result<&'static BcTables, ()> {
    static TABLES: std::sync::OnceLock<Result<BcTables, ()>> = std::sync::OnceLock::new();
    TABLES
        .get_or_init(|| bc_table_parse(BC_TABLE_BYTES))
        .as_ref()
        .map_err(|_| ())
}

/// Decodes BCPack data of BC format `bc` (1 and 3-7) from `src` into
/// `dst`, whose length supplies the block count. The stream has no size
/// or count of its own: surplus input bytes are ignored and a stream
/// that ends early is an error.
fn decode_bcp(bc: u8, src: &[u8], dst: &mut [u8]) -> Result<(), ()> {
    let tables = bc_builtin_tables()?;
    bc_decode_with(bc, src, dst, tables)
}

fn bc_decode_with(bc: u8, src: &[u8], dst: &mut [u8], t: &BcTables) -> Result<(), ()> {
    bc_decode_with_chunk(bc, src, dst, t, BC_CHUNK_BLOCKS)
}

struct BcChunkSetup {
    block_size: usize,
    widths: &'static [u8],
    per: usize,
    blocks: usize,
    stride: usize,
}

fn bc_chunk_setup(bc: u8, dst_len: usize, chunk_blocks: usize) -> Result<BcChunkSetup, ()> {
    let block_size = match bc {
        1 | 4 => 8,
        3 | 5 | 6 | 7 => 16,
        _ => return Err(()),
    };
    if dst_len == 0 || !dst_len.is_multiple_of(block_size) || chunk_blocks == 0 {
        return Err(());
    }
    let (widths, per): (&'static [u8], usize) = match bc {
        1 => (&[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1),
        3 => (&[3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7], 2),
        4 => (&[7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 1),
        5 => (&[3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 2),
        6 => (&[3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4], 2),
        _ => (&[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2),
    };
    Ok(BcChunkSetup {
        block_size,
        widths,
        per,
        blocks: dst_len / block_size,
        stride: widths.len() * per,
    })
}

fn bc_try_records(n: usize) -> Result<Vec<u8>, ()> {
    let mut records = Vec::new();
    records.try_reserve_exact(n).map_err(|_| ())?;
    records.resize(n, 0);
    Ok(records)
}

/// Chunked decode: lanes fill at most `chunk_blocks` blocks of records,
/// the chunk is validated and rebuilt into `dst`, then the lanes resume
/// for the next chunk with their state (rANS state, latches, input
/// cursor) intact. `records` is allocated once for the largest chunk
/// with `try_reserve_exact`, so an allocation failure is an `Err`
/// instead of an aborting infallible allocation, and the buffer never
/// grows to the whole stream. Rebuild history persists across chunks
/// because back references reach up to 256 blocks back.
///
/// Large multi-chunk outputs are dispatched to `bc_decode_pipelined`;
/// everything else runs this synchronous loop on the caller's thread.
///
/// Error visibility in `dst`: a chunk that fails its lane pass or its
/// BC6/BC7 pre-validation writes nothing of that chunk (validation
/// runs before any rebuild write of the chunk, which matters when
/// `dst` is guest backing). Blocks of earlier completed chunks are
/// already in `dst` when a later chunk fails; before chunking, a
/// rebuild error likewise left every earlier block written.
fn bc_decode_with_chunk(
    bc: u8,
    src: &[u8],
    dst: &mut [u8],
    t: &BcTables,
    chunk_blocks: usize,
) -> Result<(), ()> {
    let BcChunkSetup {
        block_size,
        widths,
        per,
        blocks,
        stride,
    } = bc_chunk_setup(bc, dst.len(), chunk_blocks)?;
    if blocks > chunk_blocks
        && dst.len() >= BC_PIPELINE_MIN_BYTES
        && std::thread::available_parallelism().map_or(false, |n| n.get() > 1)
    {
        return bc_decode_pipelined(bc, src, dst, t, chunk_blocks);
    }
    let chunk_records = blocks.min(chunk_blocks).checked_mul(stride).ok_or(())?;
    let mut records = bc_try_records(chunk_records)?;
    let mut history = match bc {
        1 | 3 | 4 | 5 => BcHistory::Plain(bc_try_history()?),
        6 => BcHistory::Bc6(bc_try_history()?),
        _ => BcHistory::Bc7(bc_try_history()?),
    };
    let mut lanes = BcLaneRun::new(widths);
    let mut first_block = 0;
    while first_block < blocks {
        let chunk = (blocks - first_block).min(chunk_blocks);
        let chunk_len = chunk * stride;
        lanes.run_chunk(
            t,
            per,
            stride,
            first_block + chunk,
            src,
            &mut records[..chunk_len],
        )?;
        bc_validate_chunk(bc, &records[..chunk_len], stride, t)?;
        bc_rebuild_chunk(
            bc,
            &records[..chunk_len],
            &mut dst[first_block * block_size..(first_block + chunk) * block_size],
            first_block,
            block_size,
            &mut history,
            t,
        )?;
        first_block += chunk;
    }
    Ok(())
}

/// Pipelined chunked decode with at most two chunks in flight: while
/// the caller rebuilds (validates-then-packs) the current chunk, a
/// scoped worker lane-decodes and pre-validates the next chunk into
/// the second records buffer. The lane schedule is strictly
/// sequential across chunks, so the worker starts from a copy of the
/// lane state at the current chunk boundary (`BcLaneRun` is `Copy`)
/// and returns its advanced state, which the caller adopts before
/// spawning the following chunk; the rebuild history stays on the
/// caller thread because back references make rebuilds sequential
/// anyway. The decoded bytes and the `dst` error visibility are
/// exactly the synchronous loop's: a chunk whose lane pass or
/// pre-validation fails is reported only after the previous chunk
/// has been rebuilt, and is itself never written. A worker panic is
/// reported as `Err` rather than propagated across the join.
fn bc_decode_pipelined(
    bc: u8,
    src: &[u8],
    dst: &mut [u8],
    t: &BcTables,
    chunk_blocks: usize,
) -> Result<(), ()> {
    let BcChunkSetup {
        block_size,
        widths,
        per,
        blocks,
        stride,
    } = bc_chunk_setup(bc, dst.len(), chunk_blocks)?;
    let chunk_records = blocks.min(chunk_blocks).checked_mul(stride).ok_or(())?;
    // The two in-flight records buffers are halves of one allocation,
    // handed to the rebuild and the worker as disjoint `split_at_mut`
    // slices each round (alternating by parity) — two `Vec`s swapped
    // inside a loop cannot satisfy the scoped-thread borrow rules.
    let mut records_pair = bc_try_records(chunk_records.checked_mul(2).ok_or(())?)?;
    let mut history = match bc {
        1 | 3 | 4 | 5 => BcHistory::Plain(bc_try_history()?),
        6 => BcHistory::Bc6(bc_try_history()?),
        _ => BcHistory::Bc7(bc_try_history()?),
    };
    let mut lanes = BcLaneRun::new(widths);
    let mut first_block = 0;
    let mut cur_blocks = blocks.min(chunk_blocks);
    let mut cur_first = true;
    lanes.run_chunk(
        t,
        per,
        stride,
        cur_blocks,
        src,
        &mut records_pair[..cur_blocks * stride],
    )?;
    bc_validate_chunk(bc, &records_pair[..cur_blocks * stride], stride, t)?;
    // One scope per chunk pair: spawn the next chunk's lane decode,
    // rebuild the current chunk on this thread, then join.
    loop {
        let next_first = first_block + cur_blocks;
        let has_next = next_first < blocks;
        let advanced = std::thread::scope(|scope| -> Result<bool, ()> {
            let (first_half, second_half) = records_pair.split_at_mut(chunk_records);
            let (cur_buf, next_buf) = if cur_first {
                (first_half, second_half)
            } else {
                (second_half, first_half)
            };
            let mut next_blocks = 0;
            let mut worker = None;
            if has_next {
                next_blocks = (blocks - next_first).min(chunk_blocks);
                let next_end = next_first + next_blocks;
                let lanes_in = lanes;
                let (bc_in, per_in, stride_in, t_in, src_in, next_end_in) =
                    (bc, per, stride, t, src, next_end);
                let next_slice: &mut [u8] = &mut next_buf[..next_blocks * stride];
                worker = Some(scope.spawn(move || {
                    let mut worker_lanes = lanes_in;
                    let mut buf = next_slice;
                    let result = worker_lanes
                        .run_chunk(t_in, per_in, stride_in, next_end_in, src_in, &mut *buf)
                        .and_then(|()| bc_validate_chunk(bc_in, buf, stride_in, t_in));
                    (worker_lanes, result)
                }));
            }
            bc_rebuild_chunk(
                bc,
                &cur_buf[..cur_blocks * stride],
                &mut dst[first_block * block_size..(first_block + cur_blocks) * block_size],
                first_block,
                block_size,
                &mut history,
                t,
            )?;
            let Some(worker_handle) = worker else {
                return Ok(false);
            };
            let (worker_lanes, result) = worker_handle.join().map_err(|_| ())?;
            result?;
            lanes = worker_lanes;
            cur_first = !cur_first;
            first_block = next_first;
            cur_blocks = next_blocks;
            Ok(true)
        })?;
        if !advanced {
            break;
        }
    }
    Ok(())
}

fn bc_try_history<T: Default>() -> Result<Vec<T>, ()> {
    let mut history = Vec::new();
    history.try_reserve_exact(BC_HISTORY).map_err(|_| ())?;
    history.resize_with(BC_HISTORY, Default::default);
    Ok(history)
}

enum BcHistory {
    Plain(Vec<BcPlain>),
    Bc6(Vec<(Bc6Ep, Bc6Ix)>),
    Bc7(Vec<(Bc7Ep, Bc7Ix)>),
}

fn bc_rebuild_chunk(
    bc: u8,
    records: &[u8],
    dst: &mut [u8],
    first_block: usize,
    block_size: usize,
    history: &mut BcHistory,
    t: &BcTables,
) -> Result<(), ()> {
    match bc {
        1 => {
            let BcHistory::Plain(history) = history else {
                return Err(());
            };
            bc_rebuild_plain(
                records,
                dst,
                first_block,
                history,
                block_size,
                &t.bc1,
                &BC1_W,
                bc1_residual,
                bc1_pack,
                t,
            )
        }
        3 => {
            let BcHistory::Plain(history) = history else {
                return Err(());
            };
            bc_rebuild_plain(
                records,
                dst,
                first_block,
                history,
                block_size,
                &t.bc3,
                &BC3_W,
                bc3_residual,
                bc3_pack,
                t,
            )
        }
        4 => {
            let BcHistory::Plain(history) = history else {
                return Err(());
            };
            bc_rebuild_plain(
                records,
                dst,
                first_block,
                history,
                block_size,
                &t.bc4,
                &BC4_W,
                bc4_residual,
                bc4_pack,
                t,
            )
        }
        5 => {
            let BcHistory::Plain(history) = history else {
                return Err(());
            };
            bc_rebuild_plain(
                records,
                dst,
                first_block,
                history,
                block_size,
                &t.bc5,
                &BC5_W,
                bc5_residual,
                bc5_pack,
                t,
            )
        }
        6 => {
            let BcHistory::Bc6(history) = history else {
                return Err(());
            };
            bc_rebuild_bc6(records, dst, first_block, history, &t.bc6)
        }
        _ => {
            let BcHistory::Bc7(history) = history else {
                return Err(());
            };
            bc_rebuild_bc7(records, dst, first_block, history, t)
        }
    }
}

/// BC6 endpoint modes are `s[30] + 1` and must land in 1..=14.
fn bc6_mode(s: &[u8]) -> u8 {
    s[30].wrapping_add(1)
}

/// The BC7 control word for a record's mode/partition symbols.
fn bc7_ctrl(s: &[u8], t: &BcTables) -> u16 {
    t.ctrl7[usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31)]
}

/// Pre-validates one chunk's BC6 modes / BC7 control words before the
/// chunk is rebuilt into the caller's destination, so a bad control in
/// the chunk fails without any block of the chunk being written. The
/// plain formats have no invalid records and skip this. The rebuilds
/// keep their own checks (now unreachable for a validated chunk) as a
/// guard against the two drifting apart.
fn bc_validate_chunk(bc: u8, records: &[u8], stride: usize, t: &BcTables) -> Result<(), ()> {
    match bc {
        6 => {
            for s in records.chunks_exact(stride) {
                if !(1..=14).contains(&bc6_mode(s)) {
                    return Err(());
                }
            }
        }
        7 => {
            for s in records.chunks_exact(stride) {
                if bc7_ctrl(s, t) == 0 {
                    return Err(());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

// --- rANS lanes -----------------------------------------------------------
//
// Branchless scalar lane core. This is the scalar form of the production
// "Quick" lane step: instead of an `Option` latch / `Option` output, a
// per-lane stalled flag and a bucket-0 branch, presence and stall state
// are packed flag bits in the lane row and one mask in the run, the
// payload transitions are conditional selects, and the symbol decode
// folds bucket 0 into the reciprocal path (see `bc_decode_symbol`). No
// SIMD is involved, so this stays portable to every ARM64 target Xenora
// supports.
//
// Lane state is one fused row (`BcRow`, 16 bytes): the rANS state `x`,
// the fragment bytes remaining `left`, a packed `ctl` word (model,
// phase, long/reset flags, width, latch byte) and a packed `state` word
// (need / latch-present / output-present flags and the output byte), so
// stepping a lane touches one compact struct. `BcLaneRun` schedules the
// rows steps-first per round: every lane that is not stalled steps,
// then input bytes are fed in lane order (at most eight per round,
// exactly the byte-to-lane assignment of the previous per-lane
// schedule) and finished outputs are delivered. The per-lane order of
// step -> feed -> stall -> deliver is preserved inside each round, so
// the sequence of rounds, the delivered records and the idle-round
// error are unchanged; only whole-round passes replace the interleaved
// per-lane pass.

/// One lane's fused state. `ctl` packs model (bits 0-7), phase (8-9),
/// long (10), reset (11), width (12-15) and the latch byte (16-23);
/// `state` packs need (bit 0), latch present (bit 1), output present
/// (bit 2) and the output byte (bits 8-15). Latch and output bytes are
/// only meaningful while their present bit is set.
#[derive(Clone, Copy, Default)]
struct BcRow {
    x: u32,
    left: u32,
    ctl: u32,
    state: u32,
}

/// Decodes one symbol from `x` (`x > BC_LOW` at every call site in the
/// lane step). Bucket 0 folds into the same reciprocal formula as every
/// other bucket: its stored reciprocal is 0, so the quotient is 0 and
/// the symbol base `(1 << bucket) >> 1` is 0; subtracting the bucket-0
/// flag from the frequency and the remainder reproduces the special
/// case (effective frequency `f - 1`, remainder `slot - 1`). The bucket
/// itself comes from the per-model hint table plus the usual short
/// forward scan (the hint is exact for almost every slot).
#[inline(always)]
fn bc_decode_symbol(t: &BcTables, model: u32, x: u32) -> (u32, u32) {
    let m = model as usize;
    let slot = x & 0xffff;
    let starts = &t.start[m];
    let mut bucket = u32::from(t.bucket_hint[m][(slot >> 8) as usize]);
    while starts[bucket as usize + 1] <= slot {
        bucket += 1;
    }
    let bucket0 = u32::from(bucket == 0);
    let f = t.freq[m][bucket as usize];
    let offset = slot.wrapping_sub(starts[bucket as usize]);
    let q = ((u64::from(offset) * t.recip[m][bucket as usize]) >> 32) as u32;
    let sym = ((1u32 << bucket) >> 1).wrapping_add(q);
    let rem = offset.wrapping_sub(q.wrapping_mul(f)).wrapping_sub(bucket0);
    let nx = (x >> 16)
        .wrapping_mul(f.wrapping_sub(bucket0))
        .wrapping_add(rem);
    (sym, nx)
}

impl BcRow {
    /// One lane step, returning the new `state` word. Header phases
    /// consume a latched byte and return at once when none is latched.
    /// The payload phase selects its next state with conditional moves:
    /// refill below `BC_LOW`, decode above it (at exactly `BC_LOW`
    /// neither happens), otherwise keep the refilled state or end the
    /// fragment, keeping the pre-refill `x` on a refill-ending step
    /// unless the reset flag clears it.
    #[inline(always)]
    fn step(&mut self, t: &BcTables) -> u32 {
        let x0 = self.x;
        let left0 = self.left;
        let ctl0 = self.ctl;
        let state0 = self.state;
        let phase = (ctl0 >> 8) & 3;

        if phase != 3 {
            if state0 & 0b10 == 0 {
                return state0;
            }
            let long = (ctl0 >> 10) & 1;
            let latch_byte = (ctl0 >> 16) & 0xff;
            let (left_new, phase_new) = if phase == 0 {
                (0, 1)
            } else if phase == 1 {
                if long != 0 {
                    (latch_byte, 2)
                } else {
                    (latch_byte + 1, 3)
                }
            } else {
                (((latch_byte << 8) | left0).wrapping_add(257), 3)
            };
            let (model_new, long_new, reset_new) = if phase == 0 {
                let width = (ctl0 >> 12) & 15;
                (
                    (width - (latch_byte >> 6)) * 16 + (latch_byte & 15),
                    (latch_byte >> 5) & 1,
                    (latch_byte >> 4) & 1,
                )
            } else {
                (ctl0 & 0xff, long, (ctl0 >> 11) & 1)
            };
            let ctl_new = model_new
                | (phase_new << 8)
                | (long_new << 10)
                | (reset_new << 11)
                | (ctl0 & 0xffff_f000);
            // need = 1, latch consumed, output state preserved.
            let state_new = 1 | (state0 & 0xff04);
            self.left = left_new;
            self.ctl = ctl_new;
            self.state = state_new;
            return state_new;
        }

        let has = (state0 >> 1) & 1;
        let refill = has & u32::from(x0 < BC_LOW);
        let left_pay = left0.wrapping_sub(refill);
        let x_refilled = if refill != 0 {
            (x0 << 8) | ((ctl0 >> 16) & 0xff)
        } else {
            x0
        };
        let latch_left = has & !refill;
        let no_latch = u32::from(latch_left == 0);

        let (decoded, sym, x_decoded) = if x_refilled > BC_LOW {
            let (sym, nx) = bc_decode_symbol(t, ctl0 & 0xff, x_refilled);
            (true, sym, nx)
        } else {
            (false, 0, 0)
        };
        let finished = !decoded && left_pay == 0;
        let need_pay = if finished {
            no_latch
        } else {
            u32::from(left_pay != 0) & no_latch
        };
        let x_new = if decoded {
            x_decoded
        } else if finished {
            if (ctl0 >> 11) & 1 != 0 { 0 } else { x0 }
        } else {
            x_refilled
        };
        let (out_has_new, out_new) = if decoded {
            (1, sym & 0xff)
        } else {
            ((state0 >> 2) & 1, (state0 >> 8) & 0xff)
        };
        let ctl_new = (ctl0 & !0x300) | (u32::from(!finished) * 3 << 8);
        let state_new = need_pay | (latch_left << 1) | (out_has_new << 2) | (out_new << 8);
        self.x = x_new;
        self.left = left_pay;
        self.ctl = ctl_new;
        self.state = state_new;
        state_new
    }
}

/// Resumable lane schedule: each round the lanes step in order and take
/// at most eight input bytes between them, delivering `per` symbols per
/// lane per block into the current chunk's records. A lane that has
/// delivered a symbol waits for the others at the same position before
/// stepping again. A chunk ends between rounds at a block boundary, so
/// every piece of schedule state (lane rows, the delivered-symbol mask,
/// the step-gating stall mask and the input cursor) carries into the next chunk unchanged; only `at`, the offset
/// into the records buffer, resets because each chunk has its own
/// records slice.
#[derive(Clone, Copy)]
struct BcLaneRun {
    lanes: [BcRow; 16],
    lane_count: usize,
    full: u32,
    pos: usize,
    done: u32,
    stalled: u32,
    idle: u32,
    at: usize,
    next: usize,
}

impl BcLaneRun {
    fn new(widths: &[u8]) -> Self {
        let mut lanes = [BcRow::default(); 16];
        for (lane, &width) in lanes[..widths.len()].iter_mut().zip(widths) {
            lane.ctl = u32::from(width) << 12;
            lane.state = 1; // need
        }
        Self {
            lanes,
            lane_count: widths.len(),
            full: (1u32 << widths.len()) - 1,
            pos: 0,
            done: 0,
            stalled: 0,
            idle: 0,
            at: 0,
            next: 0,
        }
    }

    /// Runs rounds until `end_block` blocks have been delivered into
    /// `records` (this chunk's slice, starting at offset 0). Each round
    /// steps every lane that is not stalled, then makes one feed and
    /// deliver pass in lane order; the per-lane order of step -> feed ->
    /// stall -> deliver, the eight-byte round budget and the waiting
    /// rule are exactly those of the interleaved schedule, so rounds,
    /// delivered records and the idle-round error are unchanged.
    fn run_chunk(
        &mut self,
        t: &BcTables,
        per: usize,
        stride: usize,
        end_block: usize,
        src: &[u8],
        records: &mut [u8],
    ) -> Result<(), ()> {
        debug_assert_eq!(self.pos % per, 0, "chunks end at block boundaries");
        self.at = 0;
        while self.pos < end_block * per {
            // Steps first: every lane not stalled by the previous round.
            let stepping = !self.stalled & self.full;
            let mut bit = 1u32;
            for lane in self.lanes[..self.lane_count].iter_mut() {
                if stepping & bit != 0 {
                    lane.step(t);
                }
                bit <<= 1;
            }

            // Feed and deliver in lane order. The budget a lane saw is
            // the feed count before it; a lane that still needs a byte
            // after the budget is spent stalls for a round, and a lane
            // holding a finished output while already delivered at this
            // position waits (and is not fed) until the position moves.
            let mut feeds = 0u32;
            let mut stalled_next = 0u32;
            let mut moved = false;
            let mut bit = 1u32;
            for (j, lane) in self.lanes[..self.lane_count].iter_mut().enumerate() {
                let before = feeds;
                let need_j = lane.state & 1;
                let wait_j = ((lane.state >> 2) & 1) & ((self.done >> j) & 1);
                if need_j != 0
                    && wait_j == 0
                    && feeds < BC_ROUND_BYTES as u32
                    && let Some(&byte) = src.get(self.next)
                {
                    self.next += 1;
                    feeds += 1;
                    lane.ctl = (lane.ctl & !(0xff << 16)) | (u32::from(byte) << 16);
                    lane.state |= 1 << 1;
                }
                let stalled_j = wait_j != 0 || (need_j != 0 && before >= BC_ROUND_BYTES as u32);
                if stalled_j {
                    stalled_next |= bit;
                } else if lane.state & 0b100 != 0 {
                    records[self.at + j * per] = ((lane.state >> 8) & 0xff) as u8;
                    lane.state &= !(1 << 2);
                    self.done |= bit;
                    moved = true;
                }
                bit <<= 1;
            }
            self.stalled = stalled_next;

            if self.done == self.full {
                self.pos += 1;
                self.at += if self.pos.is_multiple_of(per) {
                    stride - per + 1
                } else {
                    1
                };
                self.done = 0;
                moved = true;
            }
            self.idle = if feeds > 0 || moved { 0 } else { self.idle + 1 };
            if self.idle > 3 {
                return Err(());
            }
        }
        Ok(())
    }
}
// --- shared reconstruction helpers ---------------------------------------

fn bc_spread(v: u8) -> u8 {
    (0..4).fold(0, |acc, k| acc | (v >> k & 1) << (2 * k))
}

fn bc_interleave(a: u8, b: u8) -> u8 {
    bc_spread(a) | bc_spread(b) << 1
}

/// The record's two back references (endpoint, index). On paired layouts
/// the first two symbol pairs are nibble-interleaved, and one reference
/// is the other zigzag-shifted by the interleaved byte.
fn bc_refs(s: &[u8], paired: bool) -> (usize, usize) {
    let (d, ix) = if paired {
        (bc_interleave(s[0], s[1]), bc_interleave(s[2], s[3]))
    } else {
        (s[0], s[1])
    };
    let delta = (d >> 1) ^ (d & 1).wrapping_neg();
    (usize::from(ix.wrapping_add(delta)), usize::from(ix))
}

fn bc_pick<'a, T>(i: usize, r: usize, history: &'a [T], dict: &'a [T], zero: &'a T) -> &'a T {
    match r {
        0 => zero,
        r if r <= i => &history[(i - r) % BC_HISTORY],
        r => &dict[r - i - 1],
    }
}

/// Zigzag residual (0, -1, 1, -2, ...) modulo 2^bits.
fn bc_zz(v: u8, bits: u32) -> u8 {
    let mask = ((1u32 << bits) - 1) as u8;
    ((v >> 1) ^ if v & 1 != 0 { mask } else { 0 }) & mask
}

/// Two 4-bit halves of a byte as zigzag-coded signed residuals, in
/// either order.
fn bc_nibbles(b: u8, odd_first: bool) -> [i16; 2] {
    let half = |v: u8| (0..4).fold(0u8, |acc, k| acc | (v >> (2 * k) & 1) << k);
    let z = |u: u8| i16::from(u >> 1) ^ -i16::from(u & 1);
    let (even, odd) = (z(half(b)), z(half(b >> 1)));
    if odd_first { [odd, even] } else { [even, odd] }
}

/// Adds an index residual to a reference index, both left-aligned to
/// 16 bits at their own widths.
fn bc_add_index(cur: i16, bits: u8, refv: i16, ref_bits: u8) -> i16 {
    let up = |v: i16, b: u8| {
        if b == 0 || b > 16 {
            0
        } else {
            (v as u16) << (16 - b)
        }
    };
    let sum = up(cur, bits).wrapping_add(up(refv, ref_bits)) as i16;
    if bits == 0 { 0 } else { sum >> (16 - bits) }
}

#[derive(Default)]
struct BcBits {
    v: u128,
    at: u32,
}

impl BcBits {
    fn put(&mut self, value: u64, n: u32) {
        if n > 0 && self.at < 128 {
            self.v |= (u128::from(value) & ((1u128 << n) - 1)) << self.at;
        }
        self.at += n;
    }
}

// --- plain formats (BC1, BC3, BC4, BC5) -----------------------------------

struct BcWidths {
    ep: [u8; 8],
    ix: [u8; 32],
    paired: bool,
}

const fn bc_widths(ep: [u8; 8], ix3: usize, ix2: usize, paired: bool) -> BcWidths {
    let mut ix = [0; 32];
    let mut k = 0;
    while k < ix3 + ix2 {
        ix[k] = if k < ix3 { 3 } else { 2 };
        k += 1;
    }
    BcWidths { ep, ix, paired }
}

const BC1_W: BcWidths = bc_widths([5, 6, 5, 5, 6, 5, 0, 0], 0, 16, false);
const BC3_W: BcWidths = bc_widths([5, 6, 5, 5, 6, 5, 8, 8], 16, 16, true);
const BC4_W: BcWidths = bc_widths([8, 8, 0, 0, 0, 0, 0, 0], 16, 0, false);
const BC5_W: BcWidths = bc_widths([8, 8, 8, 8, 0, 0, 0, 0], 32, 0, true);

fn bc_rebuild_plain(
    records: &[u8],
    dst: &mut [u8],
    first_block: usize,
    history: &mut [BcPlain],
    block_size: usize,
    dict: &[BcPlain],
    w: &BcWidths,
    residual: fn(&BcTables, &[u8]) -> BcPlain,
    pack: fn(&BcPlain, &mut [u8]),
    t: &BcTables,
) -> Result<(), ()> {
    let stride = records.len() / (dst.len() / block_size);
    let zero = BcPlain::default();
    for k in 0..dst.len() / block_size {
        let i = first_block + k;
        let s = &records[k * stride..(k + 1) * stride];
        let block = &mut dst[k * block_size..(k + 1) * block_size];
        let (ep_ref, ix_ref) = bc_refs(s, w.paired);
        let ep_ref = bc_pick(i, ep_ref, history, dict, &zero).ep;
        let ix_ref = bc_pick(i, ix_ref, history, dict, &zero).ix;
        let mut v = residual(t, s);
        for ((val, r), bits) in v.ep.iter_mut().zip(ep_ref).zip(w.ep) {
            *val = (*val).wrapping_add(r) & ((1u16 << bits) - 1) as u8;
        }
        for ((val, r), bits) in v.ix.iter_mut().zip(ix_ref).zip(w.ix) {
            *val = (*val).wrapping_add(r) & ((1u8 << bits) - 1);
        }
        history[i % BC_HISTORY] = v;
        pack(&v, block);
    }
    Ok(())
}

/// 2-bit index residuals: one symbol per 2x2 quad of pixels.
fn bc_quads(rank: &[u8; 256], s: &[u8], ix: &mut [u8]) {
    for (q, &sym) in s.iter().enumerate() {
        let v = rank[usize::from(sym)];
        let base = (q >> 1) * 8 + (q & 1) * 2;
        for (k, p) in [0, 1, 4, 5].into_iter().enumerate() {
            ix[base + p] = v >> (2 * k) & 3;
        }
    }
}

/// 3-bit index residuals: one symbol per two pixels in raster order.
fn bc_pairs(rank: &[u8; 64], s: &[u8], ix: &mut [u8]) {
    for (k, &sym) in s.iter().enumerate() {
        let v = rank[usize::from(sym & 63)];
        ix[2 * k] = v & 7;
        ix[2 * k + 1] = v >> 4 & 7;
    }
}

fn bc1_residual(t: &BcTables, s: &[u8]) -> BcPlain {
    let mut v = BcPlain::default();
    for (k, bits) in [5, 6, 5, 5, 6, 5].into_iter().enumerate() {
        v.ep[k] = bc_zz(s[2 + k], bits);
    }
    bc_quads(&t.rank1, &s[8..12], &mut v.ix);
    v
}

fn bc3_residual(t: &BcTables, s: &[u8]) -> BcPlain {
    let mut v = BcPlain {
        ep: [
            bc_zz(s[14], 5),
            bc_zz(s[16], 6),
            bc_zz(s[18], 5),
            bc_zz(s[15], 5),
            bc_zz(s[17], 6),
            bc_zz(s[19], 5),
            bc_zz(s[4], 8),
            bc_zz(s[5], 8),
        ],
        ..Default::default()
    };
    bc_pairs(&t.rank3a, &s[6..14], &mut v.ix[..16]);
    bc_quads(&t.rank3c, &s[20..24], &mut v.ix[16..]);
    v
}

fn bc4_residual(t: &BcTables, s: &[u8]) -> BcPlain {
    let mut v = BcPlain::default();
    v.ep[..2].copy_from_slice(&[bc_zz(s[2], 8), bc_zz(s[3], 8)]);
    bc_pairs(&t.rank4, &s[4..12], &mut v.ix[..16]);
    v
}

fn bc5_residual(t: &BcTables, s: &[u8]) -> BcPlain {
    let mut v = BcPlain::default();
    for k in 0..4 {
        v.ep[k] = bc_zz(s[4 + k], 8);
    }
    bc_pairs(&t.rank5, &s[8..24], &mut v.ix);
    v
}

const BC1_CODE: [u32; 4] = [0, 2, 3, 1];
const BC4_CODE: [u64; 8] = [0, 2, 3, 4, 5, 6, 7, 1];

fn bc1_color(ep: &[u8], ix: &[u8], out: &mut [u8]) {
    let c0 = u16::from(ep[0]) << 11 | u16::from(ep[1]) << 5 | u16::from(ep[2]);
    let c1 = u16::from(ep[3]) << 11 | u16::from(ep[4]) << 5 | u16::from(ep[5]);
    let bits = (0..16).fold(0, |acc, p| {
        acc | BC1_CODE[usize::from(ix[p] & 3)] << (2 * p)
    });
    out[..2].copy_from_slice(&c0.to_le_bytes());
    out[2..4].copy_from_slice(&c1.to_le_bytes());
    out[4..8].copy_from_slice(&bits.to_le_bytes());
}

/// One BC4 half: endpoints are stored 128 below their decoded value.
fn bc4_alpha(e0: u8, e1: u8, ix: &[u8], out: &mut [u8]) {
    let bits = (0..16).fold(0u64, |acc, p| {
        acc | BC4_CODE[usize::from(ix[p] & 7)] << (16 + 3 * p)
    });
    let v = u64::from(e0 ^ 0x80) | u64::from(e1 ^ 0x80) << 8 | bits;
    out[..8].copy_from_slice(&v.to_le_bytes());
}

fn bc1_pack(v: &BcPlain, out: &mut [u8]) {
    bc1_color(&v.ep, &v.ix, out);
}

fn bc3_pack(v: &BcPlain, out: &mut [u8]) {
    bc4_alpha(v.ep[6], v.ep[7], &v.ix[..16], &mut out[..8]);
    bc1_color(&v.ep, &v.ix[16..], &mut out[8..]);
}

fn bc4_pack(v: &BcPlain, out: &mut [u8]) {
    bc4_alpha(v.ep[0], v.ep[1], &v.ix, out);
}

fn bc5_pack(v: &BcPlain, out: &mut [u8]) {
    bc4_alpha(v.ep[0], v.ep[1], &v.ix[..16], &mut out[..8]);
    bc4_alpha(v.ep[2], v.ep[3], &v.ix[16..], &mut out[8..]);
}

// --- BC7 ------------------------------------------------------------------

// Public BC7 partition anchor indices (the second subset's anchor for
// two-subset partitions, and the second/third anchors for three).
const BC7_ANCHOR2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
const BC7_ANCHOR3A: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
const BC7_ANCHOR3B: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

/// Endpoint bits of R G B A per mode, before p-bits and rotation.
const BC7_BITS: [[u8; 4]; 8] = [
    [4, 4, 4, 0],
    [6, 6, 6, 0],
    [5, 5, 5, 0],
    [7, 7, 7, 0],
    [5, 5, 5, 6],
    [7, 7, 7, 8],
    [7, 7, 7, 7],
    [5, 5, 5, 5],
];
/// Index bits of the primary and secondary index sets per mode.
const BC7_INDEX: [[u8; 2]; 8] = [
    [3, 0],
    [3, 0],
    [2, 0],
    [2, 0],
    [3, 2],
    [2, 2],
    [4, 0],
    [2, 0],
];

fn bc7_has_pbits(mode: u16) -> bool {
    matches!(mode, 0 | 1 | 3 | 6 | 7)
}

/// Channel precisions of a BC7 control word: rotation swaps the alpha
/// precision with a colour channel's; otherwise a p-bit mode widens red.
fn bc7_precision(ctrl: u16) -> [u8; 4] {
    let (mode, rot) = (ctrl & 7, usize::from(ctrl >> 3 & 3));
    let mut p = BC7_BITS[usize::from(mode)];
    if rot != 0 {
        p.swap(3, rot - 1);
    } else if bc7_has_pbits(mode) {
        p[0] += 1;
    }
    p
}

fn bc_rebuild_bc7(
    records: &[u8],
    dst: &mut [u8],
    first_block: usize,
    history: &mut [(Bc7Ep, Bc7Ix)],
    t: &BcTables,
) -> Result<(), ()> {
    let blocks = dst.len() / 16;
    let zero = (Bc7Ep::default(), Bc7Ix::default());
    for k in 0..blocks {
        let i = first_block + k;
        let s = &records[k * 32..(k + 1) * 32];
        let block = &mut dst[k * 16..(k + 1) * 16];
        let (ep_ref, ix_ref) = bc_refs(s, true);
        let ctrl = bc7_ctrl(s, t);
        if ctrl == 0 {
            return Err(());
        }
        let mode = usize::from(ctrl & 7);
        let subsets = usize::from((ctrl & 0xff) >> 6);
        let prec = bc7_precision(ctrl);
        let three = subsets == 3;
        let or0 = |v: u8| if three { 0 } else { v };
        let if3 = |v: u8| if three { v } else { 0 };
        let stored = [
            [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
            [
                s[12],
                s[13],
                s[14],
                s[15],
                s[16],
                s[17],
                or0(s[18]),
                or0(s[19]),
            ],
            [
                s[20],
                s[21],
                if3(s[10]),
                if3(s[11]),
                if3(s[18]),
                if3(s[19]),
                0,
                0,
            ],
        ];
        let r = bc_pick(i, ep_ref, history, &t.bc7, &zero).0;
        let mut ep = Bc7Ep {
            ctrl,
            ..Default::default()
        };
        // Rows the reference lacks are built on its first row.
        let common = subsets.min(usize::from((r.ctrl & 0xff) >> 6));
        let columns = if prec[3] > 0 { 8 } else { 6 };
        for c in 0..columns {
            let p = prec[c / 2];
            if p == 0 {
                continue;
            }
            let mask = 0xffffu16 << (16 - p);
            for (row, st) in stored.iter().enumerate().take(subsets) {
                let v = st[c];
                let residual =
                    (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << (16 - p);
                let base = r.rows[if row < common { row } else { 0 }][c] & mask;
                ep.rows[row][c] = base.wrapping_add(residual);
            }
        }
        let bits = BC7_INDEX[mode];
        let rx = bc_pick(i, ix_ref, history, &t.bc7, &zero).1;
        let mut ix = Bc7Ix {
            bits,
            ..Default::default()
        };
        for (set, offsets) in [[22, 24, 26, 28], [12, 14, 16, 20]].into_iter().enumerate() {
            if bits[set] == 0 {
                continue;
            }
            for (k, o) in offsets.into_iter().enumerate() {
                for (b, &byte) in s[o..o + 2].iter().enumerate() {
                    let pair = bc_nibbles(byte, k < 3);
                    for (h, &v) in pair.iter().enumerate() {
                        let p = 4 * k + 2 * b + h;
                        ix.ix[set][p] = bc_add_index(v, bits[set], rx.ix[set][p], rx.bits[set]);
                    }
                }
            }
        }
        history[i % BC_HISTORY] = (ep, ix);
        bc7_pack(&ep, &ix, prec, block);
    }
    Ok(())
}

fn bc7_pack(ep: &Bc7Ep, ix: &Bc7Ix, prec: [u8; 4], out: &mut [u8]) {
    let ctrl = ep.ctrl;
    let mode = ctrl & 7;
    let subsets = usize::from((ctrl & 0xff) >> 6);
    let part = usize::from(ctrl >> 8 & 63);
    let rot = usize::from(ctrl >> 3 & 3);
    let mut w = BcBits::default();
    w.put(1 << mode, u32::from(mode) + 1);
    match mode {
        0 => w.put(part as u64, 4),
        1 | 2 | 3 | 7 => w.put(part as u64, 6),
        4 => {
            w.put(rot as u64, 2);
            w.put(u64::from(ctrl >> 5 & 1), 1);
        }
        5 => w.put(rot as u64, 2),
        _ => {}
    }
    let ends = 2 * subsets;
    let field = |row: usize, col: usize, p: u8| u64::from(ep.rows[row][col] >> (16 - p));
    let mut order = [0, 1, 2, 3];
    if rot != 0 {
        order.swap(3, rot - 1);
    }
    for ch in order {
        let p = prec[ch];
        if p == 0 {
            continue;
        }
        let drop = u32::from(ch == 0 && bc7_has_pbits(mode));
        for e in 0..ends {
            w.put(field(e / 2, 2 * ch + e % 2, p) >> drop, u32::from(p) - drop);
        }
    }
    match mode {
        1 => (0..subsets).for_each(|row| w.put(field(row, 0, prec[0]) & 1, 1)),
        m if bc7_has_pbits(m) => (0..ends).for_each(|e| w.put(field(e / 2, e % 2, prec[0]) & 1, 1)),
        _ => {}
    }
    let anchors: &[u8] = match subsets {
        2 => &[0, BC7_ANCHOR2[part]],
        3 => &[0, BC7_ANCHOR3A[part], BC7_ANCHOR3B[part]],
        _ => &[0],
    };
    let mut indices = |set: usize| {
        let bits = ix.bits[set];
        for (p, &v) in ix.ix[set].iter().enumerate() {
            let n = u32::from(bits) - u32::from(anchors.contains(&(p as u8)));
            w.put(u64::from(v as u16), n);
        }
    };
    match mode {
        4 => {
            indices(1);
            indices(0);
        }
        5 => {
            indices(0);
            indices(1);
        }
        _ => indices(0),
    }
    out.copy_from_slice(&w.v.to_le_bytes());
}

// --- BC6H -----------------------------------------------------------------

/// Endpoint bits of endpoint 0, then of the other endpoints' R, G, B, per
/// mode 1-14.
const BC6_BITS: [[u8; 4]; 15] = [
    [0; 4],
    [10, 5, 5, 5],
    [7, 6, 6, 6],
    [11, 5, 4, 4],
    [11, 4, 5, 4],
    [11, 4, 4, 5],
    [9, 5, 5, 5],
    [8, 6, 5, 5],
    [8, 5, 6, 5],
    [8, 5, 5, 6],
    [6, 6, 6, 6],
    [10, 10, 10, 10],
    [11, 9, 9, 9],
    [12, 8, 8, 8],
    [16, 4, 4, 4],
];
/// Mode code and its width, modes 1-14.
const BC6_CODE: [(u64, u32); 15] = [
    (0, 0),
    (0, 2),
    (1, 2),
    (2, 5),
    (6, 5),
    (10, 5),
    (14, 5),
    (18, 5),
    (22, 5),
    (26, 5),
    (30, 5),
    (3, 5),
    (7, 5),
    (11, 5),
    (15, 5),
];

#[derive(Clone, Copy)]
struct Bc6Run {
    ch: u8,
    ep: u8,
    first: u8,
    len: u8,
}

const fn bc6r(ch: u8, ep: u8, first: u8, len: u8) -> Bc6Run {
    Bc6Run { ch, ep, first, len }
}

const BC6_R: u8 = 0;
const BC6_G: u8 = 1;
const BC6_B: u8 = 2;
const BC6_D: Bc6Run = bc6r(3, 0, 0, 5);

/// The header field order after the mode bits, per mode 1-14 (the public
/// BC6H block layout). Modes 13 and 14 write the high base bits in
/// ascending order.
#[rustfmt::skip]
const BC6_LAYOUT: [&[Bc6Run]; 15] = [
    &[],
    &[
        bc6r(BC6_G, 2, 4, 1), bc6r(BC6_B, 2, 4, 1), bc6r(BC6_B, 3, 4, 1), bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10),
        bc6r(BC6_R, 1, 0, 5), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 5), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_G, 3, 0, 4),
        bc6r(BC6_B, 1, 0, 5), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 5), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 5),
        bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_G, 2, 5, 1), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_G, 3, 5, 1), bc6r(BC6_R, 0, 0, 7), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_B, 3, 1, 1),
        bc6r(BC6_B, 2, 4, 1), bc6r(BC6_G, 0, 0, 7), bc6r(BC6_B, 2, 5, 1), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_G, 2, 4, 1), bc6r(BC6_B, 0, 0, 7),
        bc6r(BC6_B, 3, 3, 1), bc6r(BC6_B, 3, 5, 1), bc6r(BC6_B, 3, 4, 1), bc6r(BC6_R, 1, 0, 6), bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 6),
        bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 6), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 6), bc6r(BC6_R, 3, 0, 6), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 5), bc6r(BC6_R, 0, 10, 1), bc6r(BC6_G, 2, 0, 4),
        bc6r(BC6_G, 1, 0, 4), bc6r(BC6_G, 0, 10, 1), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 4), bc6r(BC6_B, 0, 10, 1),
        bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 5), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 5), bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 4), bc6r(BC6_R, 0, 10, 1), bc6r(BC6_G, 3, 4, 1),
        bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 5), bc6r(BC6_G, 0, 10, 1), bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 4), bc6r(BC6_B, 0, 10, 1),
        bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 4), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 4),
        bc6r(BC6_G, 2, 4, 1), bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 4), bc6r(BC6_R, 0, 10, 1), bc6r(BC6_B, 2, 4, 1),
        bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 4), bc6r(BC6_G, 0, 10, 1), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 5),
        bc6r(BC6_B, 0, 10, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 4), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 4),
        bc6r(BC6_B, 3, 4, 1), bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 9), bc6r(BC6_B, 2, 4, 1), bc6r(BC6_G, 0, 0, 9), bc6r(BC6_G, 2, 4, 1), bc6r(BC6_B, 0, 0, 9), bc6r(BC6_B, 3, 4, 1),
        bc6r(BC6_R, 1, 0, 5), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 5), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_G, 3, 0, 4),
        bc6r(BC6_B, 1, 0, 5), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 5), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 5),
        bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 8), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_B, 2, 4, 1), bc6r(BC6_G, 0, 0, 8), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_G, 2, 4, 1),
        bc6r(BC6_B, 0, 0, 8), bc6r(BC6_B, 3, 3, 1), bc6r(BC6_B, 3, 4, 1), bc6r(BC6_R, 1, 0, 6), bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 5),
        bc6r(BC6_B, 3, 0, 1), bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 5), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 6),
        bc6r(BC6_R, 3, 0, 6), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 8), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_B, 2, 4, 1), bc6r(BC6_G, 0, 0, 8), bc6r(BC6_G, 2, 5, 1), bc6r(BC6_G, 2, 4, 1),
        bc6r(BC6_B, 0, 0, 8), bc6r(BC6_G, 3, 5, 1), bc6r(BC6_B, 3, 4, 1), bc6r(BC6_R, 1, 0, 5), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_G, 2, 0, 4),
        bc6r(BC6_G, 1, 0, 6), bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 5), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 5),
        bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 5), bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 8), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 4, 1), bc6r(BC6_G, 0, 0, 8), bc6r(BC6_B, 2, 5, 1), bc6r(BC6_G, 2, 4, 1),
        bc6r(BC6_B, 0, 0, 8), bc6r(BC6_B, 3, 5, 1), bc6r(BC6_B, 3, 4, 1), bc6r(BC6_R, 1, 0, 5), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_G, 2, 0, 4),
        bc6r(BC6_G, 1, 0, 5), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 6), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 5), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_R, 3, 0, 5),
        bc6r(BC6_B, 3, 3, 1), BC6_D,
    ],
    &[
        bc6r(BC6_R, 0, 0, 6), bc6r(BC6_G, 3, 4, 1), bc6r(BC6_B, 3, 0, 1), bc6r(BC6_B, 3, 1, 1), bc6r(BC6_B, 2, 4, 1), bc6r(BC6_G, 0, 0, 6),
        bc6r(BC6_G, 2, 5, 1), bc6r(BC6_B, 2, 5, 1), bc6r(BC6_B, 3, 2, 1), bc6r(BC6_G, 2, 4, 1), bc6r(BC6_B, 0, 0, 6), bc6r(BC6_G, 3, 5, 1),
        bc6r(BC6_B, 3, 3, 1), bc6r(BC6_B, 3, 5, 1), bc6r(BC6_B, 3, 4, 1), bc6r(BC6_R, 1, 0, 6), bc6r(BC6_G, 2, 0, 4), bc6r(BC6_G, 1, 0, 6),
        bc6r(BC6_G, 3, 0, 4), bc6r(BC6_B, 1, 0, 6), bc6r(BC6_B, 2, 0, 4), bc6r(BC6_R, 2, 0, 6), bc6r(BC6_R, 3, 0, 6), BC6_D,
    ],
    &[bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 10), bc6r(BC6_G, 1, 0, 10), bc6r(BC6_B, 1, 0, 10)],
    &[
        bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 9), bc6r(BC6_R, 0, 10, 1), bc6r(BC6_G, 1, 0, 9),
        bc6r(BC6_G, 0, 10, 1), bc6r(BC6_B, 1, 0, 9), bc6r(BC6_B, 0, 10, 1),
    ],
    &[
        bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 8), bc6r(BC6_R, 0, 10, 2), bc6r(BC6_G, 1, 0, 8),
        bc6r(BC6_G, 0, 10, 2), bc6r(BC6_B, 1, 0, 8), bc6r(BC6_B, 0, 10, 2),
    ],
    &[
        bc6r(BC6_R, 0, 0, 10), bc6r(BC6_G, 0, 0, 10), bc6r(BC6_B, 0, 0, 10), bc6r(BC6_R, 1, 0, 4), bc6r(BC6_R, 0, 10, 6), bc6r(BC6_G, 1, 0, 4),
        bc6r(BC6_G, 0, 10, 6), bc6r(BC6_B, 1, 0, 4), bc6r(BC6_B, 0, 10, 6),
    ],
];

fn bc6_index_bits(mode: u8) -> u8 {
    match mode {
        1..=10 => 3,
        11..=14 => 4,
        _ => 0,
    }
}

fn bc_rebuild_bc6(
    records: &[u8],
    dst: &mut [u8],
    first_block: usize,
    history: &mut [(Bc6Ep, Bc6Ix)],
    dict: &[(Bc6Ep, Bc6Ix)],
) -> Result<(), ()> {
    let blocks = dst.len() / 16;
    let zero = (
        Bc6Ep::default(),
        Bc6Ix {
            mode: 11,
            ..Default::default()
        },
    );
    let z = |v: u16| (v >> 1) ^ (v & 1).wrapping_neg();
    let wide = |a: u8, b: u8| {
        (0..8).fold(0u16, |acc, k| {
            acc | u16::from(a >> k & 1) << (2 * k) | u16::from(b >> k & 1) << (2 * k + 1)
        })
    };
    for k in 0..blocks {
        let i = first_block + k;
        let s = &records[k * 32..(k + 1) * 32];
        let block = &mut dst[k * 16..(k + 1) * 16];
        let (ep_ref, ix_ref) = bc_refs(s, true);
        let mode = bc6_mode(s);
        if !(1..=14).contains(&mode) {
            return Err(());
        }
        let two = mode < 11;
        let shift = BC6_BITS[usize::from(mode)].map(|b| 16 - u32::from(b));
        // Endpoint 0 at the base precision, the others per channel; the
        // reference is cut by the mask after the sum.
        let e0 = [wide(s[4], s[5]), wide(s[6], s[7]), wide(s[8], s[9])].map(z);
        let e1 = [wide(s[10], s[11]), wide(s[12], s[13]), wide(s[14], s[15])].map(z);
        let (e2, e3) = if two {
            (
                [s[16], s[18], s[20]].map(|v| z(u16::from(v))),
                [s[17], s[19], s[21]].map(|v| z(u16::from(v))),
            )
        } else {
            (e0, e1)
        };
        let r = bc_pick(i, ep_ref, history, dict, &zero).0;
        let mut ep = Bc6Ep::default();
        let mask = |sh: u32| 0xffffu16 << sh;
        for ((e, &rv), res) in ep.e[0].iter_mut().zip(&r.e[0]).zip(e0) {
            *e = rv.wrapping_add(res << shift[0]) & mask(shift[0]);
        }
        for (k, res) in [e1, e2, e3]
            .iter()
            .enumerate()
            .take(if two { 3 } else { 1 })
        {
            for c in 0..3 {
                ep.e[k + 1][c] =
                    r.e[k + 1][c].wrapping_add(res[c] << shift[1 + c]) & mask(shift[1 + c]);
            }
        }
        if !two {
            for c in 0..3 {
                ep.e[2][c] = (ep.e[0][c] >> shift[0]) << shift[1];
            }
            ep.e[3] = ep.e[1];
        }
        let rx = bc_pick(i, ix_ref, history, dict, &zero).1;
        let bits = bc6_index_bits(mode);
        let mut ix = Bc6Ix {
            mode,
            ..Default::default()
        };
        for k in 0..8 {
            for (h, v) in bc_nibbles(s[22 + k], k < 6).into_iter().enumerate() {
                let p = 2 * k + h;
                ix.ix[p] = bc_add_index(v, bits, rx.ix[p], bc6_index_bits(rx.mode));
            }
        }
        history[i % BC_HISTORY] = (ep, ix);
        // Packing: the working endpoint value has its top bit flipped.
        let field = |k: usize, c: usize| {
            let sh = if k == 0 { shift[0] } else { shift[1 + c] };
            u64::from((ep.e[k][c] ^ 0x8000) >> sh)
        };
        let mut w = BcBits::default();
        let (code, n) = BC6_CODE[usize::from(mode)];
        w.put(code, n);
        let part = s[31] & 31;
        for run in BC6_LAYOUT[usize::from(mode)] {
            if run.ch == 3 {
                w.put(u64::from(part), 5);
            } else {
                w.put(
                    field(usize::from(run.ep), usize::from(run.ch)) >> run.first,
                    u32::from(run.len),
                );
            }
        }
        let anchor = if two {
            BC7_ANCHOR2[usize::from(part)]
        } else {
            0
        };
        for (p, &v) in ix.ix.iter().enumerate() {
            let short = p == 0 || p == usize::from(anchor);
            let v = (v as u16).wrapping_add(1 << (bits - 1));
            w.put(u64::from(v), u32::from(bits) - u32::from(short));
        }
        block.copy_from_slice(&w.v.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod bcpack_tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Synthetic tables: uniform models (every symbol of a bucket at one
    /// frequency), simple rank tables, one BC7 control code (mode 6) and
    /// empty dictionaries. Streams for them were produced by an
    /// independent rANS encoder and lane scheduler.
    fn synthetic_tables() -> BcTables {
        let mut bytes = Vec::new();
        for m in 0..BC_MODELS {
            let g = m / 16;
            for b in 0..BC_BUCKETS {
                let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                bytes.extend_from_slice(&f.to_le_bytes());
            }
        }
        bytes.extend((0..=255u8).map(|v| v & 0x77));
        bytes.extend(0..64u8);
        bytes.extend(0..=255u8);
        bytes.extend((0..64u16).map(|v| ((v & 7) | (v >> 3) << 4) as u8));
        bytes.extend(0..64u8);
        for code in 0..512u16 {
            let ctrl: u16 = if code == 0 { 0x46 } else { 0 };
            bytes.extend_from_slice(&ctrl.to_le_bytes());
        }
        bytes.resize(BC_TABLE_SIZE, 0);
        bc_table_parse(&bytes).unwrap()
    }

    #[test]
    fn shipped_tables_parse_and_tile() {
        assert!(bc_table_parse(BC_TABLE_BYTES).is_ok());
        assert!(bc_builtin_tables().is_ok());
        assert!(bc_table_parse(&BC_TABLE_BYTES[..16]).is_err());
    }

    #[test]
    fn bc4_stream_with_back_reference() {
        // Two BC4 blocks: block 0 endpoints +10/-3, indices p&7; block 1
        // refers to block 0 for both endpoints and indices with +1
        // residuals everywhere.
        let t = synthetic_tables();
        let src = hex(
            "0000000000000000050505050404040401010101101010100201000000000000000014052068b0f803030202242424240200000000000000000000000404040410101010000000002068b0f8242424240000000000000000",
        );
        let mut dst = [0u8; 16];
        bc_decode_with(4, &src, &mut dst, &t).unwrap();
        assert_eq!(dst.to_vec(), hex("8a7dd0583fd0583f8b7e1aeb071aeb07"));
    }

    #[test]
    fn bc1_stream() {
        let t = synthetic_tables();
        let src = hex(
            "00000000000000000404030303030303010120402020402001010000000000000000a0145018381002020000000000000000000000000000000000000000010101010101010100000000000000000000040404040101010100000000504642250000000000000000",
        );
        let mut dst = [0u8; 8];
        bc_decode_with(1, &src, &mut dst, &t).unwrap();
        assert_eq!(dst.to_vec(), hex("a557e1f0b08aa338"));
    }

    /// Streams packed for the shipped tables (each lane a uniform-model
    /// rANS fragment in schedule order), decoded against reference
    /// outputs produced independently of this decoder.
    #[test]
    fn builtin_streams_for_every_format() {
        let cases: [(u8, &str, &str); 5] = [
            (
                1,
                "0000000000000000050504040404040401010410040410040201000000000000000070ccc0e888380303e8083860c4b0020000000000000000000000050505050101010100000000ec11365bfb20456a00000000000000000000",
                "cc3c3c8aa3e0cdcae8c407bf0be31beb",
            ),
            (
                3,
                "000000000000000005050706060606050101010101010110000000000000000002039fa4ccf41c8d0302c4386088b0b0030313749cc4ec50000000000605070701100101000300006d29ef390050145e3ef063ad0202380830588000d00088d20000000000000000000000",
                "30e2e2a082471f175dbe05580cf2eacd26fe4c2c4513f7eb50a5548379c97a88",
            ),
            (
                5,
                "00000000000000000505070706060606010101010101010100000000000000000203a2ecd80128500302c7116c95bce4030392dc98c0e8100000000006060606010101010000000078a0c8f00c345c84386088b00202b7012c547ca4ccf41c44000000000000000000000000",
                "d11cdf0cdc013aaaf677e9b6b4bda1941ac07aed1a571e10647628b65a80b969",
            ),
            (
                6,
                "000000000000000005050707070505050101010101101010000000000003010402030e58a266b0020302337dc788d82d0303c00a541868b80000000000000000060606070707070501010101010101100000000000000001285078a8f23c8652bce40ccd1761ab18f018405aa4ee38280202e52f7900000084acd47fc9135d000000000000000000000000000000000000",
                "e3e5f82f48f9f9088f2de147bb3a3907036834c0c31e08d4eba9f7fc03096b1f",
            ),
            (
                7,
                "0000000000000000050507070707070601010101010101100000000000000000020380ca145ea8e40302a5ef3983cd2e0303ee3882cc16c000000000000000000605060707070705101001010101011000020000000000087834401a64aef800c258d43f89d31d0954c8f888d21c66330202135da7f13b0a9e008cadf7418b05000000000000000000000000000000000000000000000101010101010101000000000000000000000000000000000101010000000000",
                "803fb08a1594a91afe3d3fb412ace99c80ff8eaf879ce27af3d4d2da77db63e6",
            ),
        ];
        for (bc, src, expected) in cases {
            let expected = hex(expected);
            let mut dst = vec![0u8; expected.len()];
            decode_bcp(bc, &hex(src), &mut dst).unwrap();
            assert_eq!(dst, expected, "BC{bc}");
        }
    }

    #[test]
    fn malformed_inputs_are_errors_not_panics() {
        let t = synthetic_tables();
        let src = hex(
            "0000000000000000050505050404040401010101101010100201000000000000000014052068b0f803030202242424240200000000000000000000000404040410101010000000002068b0f8242424240000000000000000",
        );
        let mut dst = [0u8; 16];
        assert!(bc_decode_with(4, &src[..src.len() / 2], &mut dst, &t).is_err());
        assert!(bc_decode_with(4, &[], &mut dst, &t).is_err());
        assert!(bc_decode_with(4, &src, &mut dst[..12], &t).is_err());
        assert!(bc_decode_with(4, &src, &mut [], &t).is_err());
        assert!(bc_decode_with(2, &src, &mut dst, &t).is_err());
        assert!(bc_decode_with(4, &src, &mut [0u8; 24], &t).is_err());
    }

    /// The same independently produced streams and expected outputs as
    /// the single-chunk tests, decoded with a one-block chunk so the
    /// lane state pauses and resumes at every block boundary (and with
    /// two-block and production-size chunks). Chunking must not change
    /// a decoded byte.
    #[test]
    fn chunk_boundaries_match_known_answers() {
        let t = synthetic_tables();
        let src4 = hex(
            "0000000000000000050505050404040401010101101010100201000000000000000014052068b0f803030202242424240200000000000000000000000404040410101010000000002068b0f8242424240000000000000000",
        );
        for chunk in [1, 2, BC_CHUNK_BLOCKS] {
            let mut dst = [0u8; 16];
            bc_decode_with_chunk(4, &src4, &mut dst, &t, chunk).unwrap();
            assert_eq!(
                dst.to_vec(),
                hex("8a7dd0583fd0583f8b7e1aeb071aeb07"),
                "BC4 chunk={chunk}"
            );
            // Pipelined worker lane-decode must land the same bytes,
            // including the back reference in block 1 across the
            // chunk boundary at chunk=1.
            let mut pipelined = [0u8; 16];
            bc_decode_pipelined(4, &src4, &mut pipelined, &t, chunk).unwrap();
            assert_eq!(
                pipelined.to_vec(),
                hex("8a7dd0583fd0583f8b7e1aeb071aeb07"),
                "BC4 pipelined chunk={chunk}"
            );
        }
        let cases: [(u8, &str, &str); 5] = [
            (
                1,
                "0000000000000000050504040404040401010410040410040201000000000000000070ccc0e888380303e8083860c4b0020000000000000000000000050505050101010100000000ec11365bfb20456a00000000000000000000",
                "cc3c3c8aa3e0cdcae8c407bf0be31beb",
            ),
            (
                3,
                "000000000000000005050706060606050101010101010110000000000000000002039fa4ccf41c8d0302c4386088b0b0030313749cc4ec50000000000605070701100101000300006d29ef390050145e3ef063ad0202380830588000d00088d20000000000000000000000",
                "30e2e2a082471f175dbe05580cf2eacd26fe4c2c4513f7eb50a5548379c97a88",
            ),
            (
                5,
                "00000000000000000505070706060606010101010101010100000000000000000203a2ecd80128500302c7116c95bce4030392dc98c0e8100000000006060606010101010000000078a0c8f00c345c84386088b00202b7012c547ca4ccf41c44000000000000000000000000",
                "d11cdf0cdc013aaaf677e9b6b4bda1941ac07aed1a571e10647628b65a80b969",
            ),
            (
                6,
                "000000000000000005050707070505050101010101101010000000000003010402030e58a266b0020302337dc788d82d0303c00a541868b80000000000000000060606070707070501010101010101100000000000000001285078a8f23c8652bce40ccd1761ab18f018405aa4ee38280202e52f7900000084acd47fc9135d000000000000000000000000000000000000",
                "e3e5f82f48f9f9088f2de147bb3a3907036834c0c31e08d4eba9f7fc03096b1f",
            ),
            (
                7,
                "0000000000000000050507070707070601010101010101100000000000000000020380ca145ea8e40302a5ef3983cd2e0303ee3882cc16c000000000000000000605060707070705101001010101011000020000000000087834401a64aef800c258d43f89d31d0954c8f888d21c66330202135da7f13b0a9e008cadf7418b05000000000000000000000000000000000000000000000101010101010101000000000000000000000000000000000101010000000000",
                "803fb08a1594a91afe3d3fb412ace99c80ff8eaf879ce27af3d4d2da77db63e6",
            ),
        ];
        for chunk in [1, 2, BC_CHUNK_BLOCKS] {
            for (bc, src, expected) in cases {
                let expected = hex(expected);
                let mut dst = vec![0u8; expected.len()];
                bc_decode_with_chunk(bc, &hex(src), &mut dst, bc_builtin_tables().unwrap(), chunk)
                    .unwrap();
                assert_eq!(dst, expected, "BC{bc} chunk={chunk}");
                let mut pipelined = vec![0u8; expected.len()];
                bc_decode_pipelined(
                    bc,
                    &hex(src),
                    &mut pipelined,
                    bc_builtin_tables().unwrap(),
                    chunk,
                )
                .unwrap();
                assert_eq!(pipelined, expected, "BC{bc} pipelined chunk={chunk}");
            }
        }
    }

    /// A failed single-chunk BC6/BC7 decode (lane exhaustion or a bad
    /// mode/control caught by the chunk pre-validation) must not write
    /// any block into the destination. Synthetic tables reject almost
    /// every BC7 control and most BC6 modes, so most rounds fail.
    #[test]
    fn single_chunk_error_leaves_dst_untouched() {
        let t = synthetic_tables();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut saw_err = [false; 2];
        for round in 0..64 {
            let src: Vec<u8> = (0..96 + round % 64)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for (slot, bc) in [6, 7].into_iter().enumerate() {
                let mut dst = [0xa5u8; 32];
                if bc_decode_with(bc, &src, &mut dst, &t).is_err() {
                    assert_eq!(dst, [0xa5u8; 32], "BC{bc} round {round}");
                    saw_err[slot] = true;
                }
            }
        }
        assert_eq!(saw_err, [true, true]);
    }

    #[test]
    fn noise_never_panics() {
        let t = synthetic_tables();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for round in 0..200 {
            let len = round * 7 % 600;
            let src: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for bc in [1, 3, 4, 5, 6, 7] {
                let mut dst = vec![0u8; 16 * (1 + round % 24)];
                let _ = bc_decode_with(bc, &src, &mut dst, &t);
            }
        }
    }

    /// Pipelined decode must agree with the synchronous chunked
    /// decode on stream outcome and on the exact `dst` contents —
    /// including which earlier chunks were already written when a
    /// later chunk fails — on deterministic noise inputs.
    #[test]
    fn pipelined_matches_sync_on_noise() {
        let t = synthetic_tables();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for round in 0..40 {
            let len = round * 11 % 400;
            let src: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for bc in [1, 3, 4, 5, 6, 7] {
                for chunk in [1, 2, 5] {
                    let mut sync_dst = vec![0xa5u8; 16 * (1 + round % 12)];
                    let mut piped_dst = sync_dst.clone();
                    let sync = bc_decode_with_chunk(bc, &src, &mut sync_dst, &t, chunk);
                    let piped = bc_decode_pipelined(bc, &src, &mut piped_dst, &t, chunk);
                    assert_eq!(
                        piped.is_ok(),
                        sync.is_ok(),
                        "BC{bc} chunk={chunk} round {round}"
                    );
                    assert_eq!(piped_dst, sync_dst, "BC{bc} chunk={chunk} round {round}");
                }
            }
        }
    }

    /// Reference symbol decode with the bucket-0 special case spelled
    /// out, against which the folded branchless form is checked.
    fn ref_decode_symbol(t: &BcTables, model: u32, x: u32) -> (u32, u32) {
        let m = model as usize;
        let slot = x & 0xffff;
        let mut b = 0usize;
        while b + 1 < t.start[m].len() && t.start[m][b + 1] <= slot {
            b += 1;
        }
        if b == 0 {
            (
                0,
                (x >> 16)
                    .wrapping_mul(t.freq[m][0] - 1)
                    .wrapping_add(slot.wrapping_sub(1)),
            )
        } else {
            let offset = slot - t.start[m][b];
            let q = ((u64::from(offset) * t.recip[m][b]) >> 32) as u32;
            (
                (1u32 << (b - 1)) + q,
                (x >> 16)
                    .wrapping_mul(t.freq[m][b])
                    .wrapping_add(offset - q * t.freq[m][b]),
            )
        }
    }

    /// Reference lane step transcribed from the pre-branchless scalar
    /// schedule (`Option` latch/output, per-lane stalled flag handled by
    /// the caller there, bucket-0 special case). The packed branchless
    /// row step must reproduce it transition-for-transition, including
    /// the `BC_LOW` boundary cases. The known-answer stream tests above
    /// remain the end-to-end oracle for the whole decoder.
    #[test]
    fn branchless_row_step_matches_reference_step() {
        #[derive(Clone, Copy)]
        struct RefLane {
            width: u32,
            phase: u32,
            long: bool,
            reset: bool,
            model: u32,
            need: bool,
            latch: Option<u8>,
            out: Option<u8>,
            x: u32,
            left: u32,
        }
        fn ref_step(l: &mut RefLane, t: &BcTables) {
            if l.phase != 3 {
                let Some(b) = l.latch.take() else { return };
                let b = u32::from(b);
                l.need = true;
                match l.phase {
                    0 => {
                        l.model = (l.width - (b >> 6)) * 16 + (b & 15);
                        l.reset = b & 0x10 != 0;
                        l.long = b & 0x20 != 0;
                        l.left = 0;
                        l.phase = 1;
                    }
                    1 if l.long => {
                        l.left = b;
                        l.phase = 2;
                    }
                    1 => {
                        l.left = b + 1;
                        l.phase = 3;
                    }
                    _ => {
                        l.left = ((b << 8) | l.left) + 257;
                        l.phase = 3;
                    }
                }
                return;
            }
            let mut x = l.x;
            if x < BC_LOW
                && let Some(b) = l.latch.take()
            {
                l.left = l.left.wrapping_sub(1);
                x = (x << 8) | u32::from(b);
            }
            l.need = l.left != 0 && l.latch.is_none();
            if x > BC_LOW {
                let (sym, nx) = ref_decode_symbol(t, l.model, x);
                l.x = nx;
                l.out = Some(sym as u8);
            } else if l.left != 0 {
                l.x = x;
            } else {
                l.phase = 0;
                l.need = l.latch.is_none();
                if l.reset {
                    l.x = 0;
                }
            }
        }

        let t = bc_builtin_tables().unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for iter in 0..20_000u32 {
            let dm = (rnd() % 128) as u32;
            let dx = rnd() as u32;
            assert_eq!(
                bc_decode_symbol(t, dm, dx),
                ref_decode_symbol(t, dm, dx),
                "decode_symbol iter {iter}"
            );

            let width = 3 + (rnd() % 5) as u32;
            let phase = (rnd() % 4) as u32;
            let restore_long = rnd() & 1 != 0;
            let restore_reset = rnd() & 1 != 0;
            let model = (rnd() % 128) as u32;
            let need = rnd() & 1 != 0;
            let latch = if rnd() % 3 != 0 {
                Some(rnd() as u8)
            } else {
                None
            };
            let out = if rnd() % 3 != 0 {
                Some(rnd() as u8)
            } else {
                None
            };
            let x = match rnd() % 6 {
                0 => rnd() as u32,
                1 => BC_LOW - 1 - (rnd() % 3) as u32,
                2 => BC_LOW + (rnd() % 3) as u32,
                3 => (rnd() % 0x3_0000) as u32,
                4 => (rnd() & 0xffff) as u32,
                _ => BC_LOW,
            };
            let left = match rnd() % 4 {
                0 => 0,
                1 => (rnd() % 70_000) as u32,
                2 => (rnd() % 300) as u32,
                _ => rnd() as u32,
            };
            let mut lane = RefLane {
                width,
                phase,
                long: restore_long,
                reset: restore_reset,
                model,
                need,
                latch,
                out,
                x,
                left,
            };
            // Stale packed bytes behind absent flags must be ignored.
            let latch_byte = u32::from(latch.unwrap_or_else(|| rnd() as u8));
            let out_byte = u32::from(out.unwrap_or_else(|| rnd() as u8));
            let mut row = BcRow {
                x,
                left,
                ctl: model
                    | (phase << 8)
                    | (u32::from(restore_long) << 10)
                    | (u32::from(restore_reset) << 11)
                    | (width << 12)
                    | (latch_byte << 16),
                state: u32::from(need)
                    | (u32::from(latch.is_some()) << 1)
                    | (u32::from(out.is_some()) << 2)
                    | (out_byte << 8),
            };
            row.step(t);
            ref_step(&mut lane, t);

            assert_eq!(row.x, lane.x, "x iter {iter}");
            assert_eq!(row.left, lane.left, "left iter {iter}");
            assert_eq!(row.ctl & 0xff, lane.model, "model iter {iter}");
            assert_eq!((row.ctl >> 8) & 3, lane.phase, "phase iter {iter}");
            assert_eq!((row.ctl >> 10) & 1 != 0, lane.long, "long iter {iter}");
            assert_eq!((row.ctl >> 11) & 1 != 0, lane.reset, "reset iter {iter}");
            assert_eq!((row.ctl >> 12) & 15, lane.width, "width iter {iter}");
            assert_eq!(row.state & 1 != 0, lane.need, "need iter {iter}");
            assert_eq!(
                row.state & 0b10 != 0,
                lane.latch.is_some(),
                "latch presence iter {iter}"
            );
            if let Some(b) = lane.latch {
                assert_eq!((row.ctl >> 16) & 0xff, u32::from(b), "latch iter {iter}");
            }
            assert_eq!(
                row.state & 0b100 != 0,
                lane.out.is_some(),
                "out presence iter {iter}"
            );
            if let Some(b) = lane.out {
                assert_eq!((row.state >> 8) & 0xff, u32::from(b), "out iter {iter}");
            }
        }
    }
}
