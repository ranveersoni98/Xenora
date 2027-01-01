// SPDX-License-Identifier: GPL-3.0-or-later

//! Optional hosted profile. Only the dispatcher sees live memory and the JIT.
//! A profile orders speculation; it supplies neither instructions nor operands.
use super::*;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

const LIMIT: usize = 64;
const MAGIC: &[u8] = b"XHOT0001";
const RECORD: usize = 8 + 1 + 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hint {
    rip: u64,
    len: u8,
    digest: [u8; 32],
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid DBT hot profile")
}

fn load(path: &Path) -> io::Result<Vec<Hint>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take((MAGIC.len() + LIMIT * RECORD + 1) as u64)
        .read_to_end(&mut bytes)?;
    let body = bytes.strip_prefix(MAGIC).ok_or_else(invalid)?;
    if body.len() > LIMIT * RECORD || !body.len().is_multiple_of(RECORD) {
        return Err(invalid());
    }
    let mut hints = Vec::new();
    for record in body.chunks_exact(RECORD) {
        let rip = u64::from_le_bytes(record[..8].try_into().map_err(|_| invalid())?);
        let len = record[8];
        if !(1..=128).contains(&len)
            || rip.checked_add(u64::from(len)).is_none()
            || hints.iter().any(|h: &Hint| h.rip == rip)
        {
            return Err(invalid());
        }
        hints.push(Hint {
            rip,
            len,
            digest: record[9..].try_into().map_err(|_| invalid())?,
        });
    }
    // Pop the hottest entry first.
    hints.reverse();
    Ok(hints)
}

fn save(path: &Path, hints: &[Hint]) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let tmp = path.with_file_name(format!(
        ".xhot-{}-{}",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(MAGIC)?;
        for hint in hints.iter().take(LIMIT) {
            file.write_all(&hint.rip.to_le_bytes())?;
            file.write_all(&[hint.len])?;
            file.write_all(&hint.digest)?;
        }
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn snapshot(memory: &GuestMemory, rip: u64, len: usize) -> Option<Vec<u8>> {
    if !(1..=128).contains(&len) {
        return None;
    }
    rip.checked_add(len as u64)?;
    let bytes = (0..len)
        .map(|i| memory.fetch_instruction_byte(rip + i as u64))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    // The general comparison initializes the immutable dense-code pointer
    // even for an image region the dispatcher has never visited.
    (memory.contiguous_code_matches::<128>(rip, &bytes) == Some(true)
        && memory.hot_image_code_matches(rip, &bytes) == Some(true))
    .then_some(bytes)
}

pub(super) struct Prepared {
    source: Box<[u8]>,
    words: Box<[u32]>,
    count: usize,
    helpers: Option<Box<[Insn]>>,
}

fn prepare(hint: Hint, bytes: &[u8], integer_regions: bool) -> Option<Prepared> {
    if bytes.len() != usize::from(hint.len)
        || <[u8; 32]>::from(Sha256::digest(bytes)) != hint.digest
    {
        return None;
    }
    let mut memory = GuestMemory::new();
    memory
        .map_region_with_data(
            hint.rip,
            bytes.len(),
            MemoryPermissions::READ_EXECUTE,
            bytes,
        )
        .ok()?;
    let mut insns = Vec::new();
    let decoded = decode_block(&memory, hint.rip, MAX_BLOCK_INSTRUCTIONS, &mut insns).ok()?;
    if decoded.source.as_ref() != bytes {
        return None;
    }
    let mut asm = Arm64Assembler::new();
    let emitted = emit_translation_with_regions(
        &mut asm,
        &mut Vec::new(),
        &insns,
        decoded.next_rip,
        MAX_BLOCK_INSTRUCTIONS,
        None,
        integer_regions,
    );
    // Moving the box preserves any embedded helper operand addresses.
    Some(Prepared {
        source: decoded.source,
        words: asm.instructions().into(),
        count: insns.len(),
        helpers: emitted.helper_insns,
    })
}

#[derive(Default)]
struct Sample {
    rip: u64,
    hits: u32,
    hint: Option<Hint>,
}

pub(super) struct Hybrid {
    path: PathBuf,
    samples: Vec<Sample>,
    hints: Option<Receiver<Vec<Hint>>>,
    pending: Vec<Hint>,
    jobs: Option<SyncSender<(Hint, Vec<u8>)>>,
    writable: Arc<std::sync::atomic::AtomicBool>,
    results: Receiver<(u64, Prepared)>,
    ready: HashMap<u64, Prepared>,
    queued: usize,
    reused: usize,
    stale: usize,
}

impl Hybrid {
    pub(super) fn start(path: PathBuf, integer_regions: bool) -> io::Result<Box<Self>> {
        let (tx, hints) = sync_channel(1);
        let (jobs, rx) = sync_channel::<(Hint, Vec<u8>)>(LIMIT);
        let (out, results) = sync_channel(LIMIT);
        let input = path.clone();
        let writable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let valid = writable.clone();
        std::thread::Builder::new()
            .name("dbt-pretranslate".into())
            .spawn(move || {
                let list = match load(&input) {
                    Ok(list) => list,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                    Err(e) => {
                        eprintln!("DBT hot profile ignored: {e}");
                        return;
                    }
                };
                valid.store(true, Ordering::Release);
                if tx.send(list).is_err() {
                    return;
                }
                for (hint, bytes) in rx {
                    if let Some(block) = prepare(hint, &bytes, integer_regions)
                        && out.send((hint.rip, block)).is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(Box::new(Self {
            path,
            samples: (0..1024).map(|_| Sample::default()).collect(),
            hints: Some(hints),
            pending: Vec::new(),
            jobs: Some(jobs),
            writable,
            results,
            ready: HashMap::new(),
            queued: 0,
            reused: 0,
            stale: 0,
        }))
    }

    pub(super) fn observe(&mut self, memory: &GuestMemory, selected: &SelectedBlock) {
        self.sample(memory, selected);
        // At most one snapshot request per dispatch, even with a full profile.
        if let Some(rx) = &self.hints {
            match rx.try_recv() {
                Ok(list) => self.pending = list,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            self.hints = None;
        }
        if let Some(jobs) = &self.jobs {
            if let Some(hint) = self.pending.pop()
                && selected.key != (hint.rip, MAX_BLOCK_INSTRUCTIONS)
                && let Some(bytes) = snapshot(memory, hint.rip, hint.len.into())
                && jobs.try_send((hint, bytes)).is_ok()
            {
                self.queued += 1;
            }
            if self.pending.is_empty() {
                self.jobs = None;
            }
        }
    }

    fn sample(&mut self, memory: &GuestMemory, selected: &SelectedBlock) {
        let (rip, MAX_BLOCK_INSTRUCTIONS) = selected.key else {
            return;
        };
        let index = (rip ^ (rip >> 12)) as usize % self.samples.len();
        let slot = &mut self.samples[index];
        if slot.rip != rip {
            *slot = Sample {
                rip,
                ..Sample::default()
            };
        }
        slot.hits = slot.hits.saturating_add(1);
        if slot.hits.is_power_of_two() && slot.hits >= 2 {
            slot.hint = snapshot(memory, rip, selected.source_len).map(|bytes| Hint {
                rip,
                len: bytes.len() as u8,
                digest: Sha256::digest(bytes).into(),
            });
        }
    }

    pub(super) fn take(&mut self, rip: u64, memory: &GuestMemory) -> Option<Prepared> {
        self.ready.extend(self.results.try_iter());
        let block = self.ready.remove(&rip)?;
        if memory.hot_image_code_matches(rip, &block.source) != Some(true) {
            self.stale += 1;
            return None;
        }
        self.reused += 1;
        Some(block)
    }
}

impl Drop for Hybrid {
    fn drop(&mut self) {
        eprintln!(
            "[dbt-hot-profile] queued={} validated_hits={} stale_at_lookup={}",
            self.queued, self.reused, self.stale
        );
        if !self.writable.load(Ordering::Acquire) {
            return;
        }
        self.samples.sort_unstable_by_key(|s| Reverse(s.hits));
        let hints: Vec<_> = self
            .samples
            .iter()
            .filter_map(|s| s.hint)
            .take(LIMIT)
            .collect();
        if !hints.is_empty()
            && let Err(e) = save(&self.path, &hints)
        {
            eprintln!("DBT hot profile write failed: {e}");
        }
    }
}

impl DbtEngine {
    pub(super) fn publish_prepared(
        &mut self,
        start: u64,
        block: Prepared,
    ) -> Result<CachedBlock, ExitReason> {
        let code = self
            .jit
            .emit_block(&block.words)
            .map_err(|_| ExitReason::JitCacheExhausted)?;
        self.links.retain_operands(block.helpers);
        let native_bytes = block.words.len() * 4;
        self.metrics.blocks_compiled += 1;
        self.metrics.native_bytes_emitted += native_bytes;
        self.profile.translations += 1;
        self.profile.translated_guest_instructions += block.count as u64;
        self.profile.verified_cache_bytes += block.source.len() as u64;
        let len = block.source.len() as u64;
        self.code_start = self.code_start.min(start);
        self.code_end = self.code_end.max(start + len);
        Self::note_code_pages(
            &mut self.code_pages,
            self.family_code_pages.as_deref(),
            start,
            len,
        );
        Ok(CachedBlock {
            code,
            start,
            source: block.source.into(),
            links: std::ptr::null_mut(),
            native_bytes,
            verified_epoch: self.epoch,
            last_used: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const ENTRY: u64 = 0x10000;
    const CODE: &[u8] = &[0xb8, 42, 0, 0, 0, 0xf4];
    const WAIT: Duration = Duration::from_secs(5);

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("xhot-test-{name}-{}", std::process::id()))
    }

    fn image(bytes: &[u8], permissions: MemoryPermissions) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region_with_data(ENTRY, bytes.len(), permissions, bytes)
            .unwrap();
        memory
    }

    #[test]
    fn profile_is_bounded_and_rejects_partial_or_duplicate_records() {
        let path = path("bounds");
        let hints: Vec<_> = (0..LIMIT + 2)
            .map(|i| Hint {
                rip: ENTRY + i as u64,
                len: 1,
                digest: [0; 32],
            })
            .collect();
        save(&path, &hints).unwrap();
        assert_eq!(load(&path).unwrap().len(), LIMIT);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(&[0; RECORD]);
        fs::write(&path, &bytes).unwrap();
        assert!(load(&path).is_err());
        fs::write(&path, &bytes[..MAGIC.len() + 1]).unwrap();
        assert!(load(&path).is_err());
        save(&path, &[hints[0]; 2]).unwrap();
        assert!(load(&path).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn only_complete_immutable_blocks_can_be_reused() {
        let hint = Hint {
            rip: ENTRY,
            len: CODE.len() as u8,
            digest: Sha256::digest(CODE).into(),
        };
        let mut changed = CODE.to_vec();
        changed[1] = 43;
        assert!(prepare(hint, &changed, false).is_none());
        assert!(
            snapshot(
                &image(CODE, MemoryPermissions::READ_WRITE_EXECUTE),
                ENTRY,
                CODE.len()
            )
            .is_none()
        );
        let block = prepare(hint, CODE, false).unwrap();
        let mut hybrid = Hybrid::start(path("stale"), false).unwrap();
        hybrid.ready.insert(ENTRY, block);
        let memory = image(&changed, MemoryPermissions::READ_EXECUTE);
        snapshot(&memory, ENTRY, CODE.len()).unwrap();
        assert!(hybrid.take(ENTRY, &memory).is_none());
        let short = &CODE[..5];
        assert!(
            prepare(
                Hint {
                    len: 5,
                    digest: Sha256::digest(short).into(),
                    ..hint
                },
                short,
                false
            )
            .is_none()
        );
    }

    #[test]
    fn later_engine_publishes_worker_output_and_invalidates_on_patch() {
        let path = path("launch");
        let _ = fs::remove_file(&path);
        let mut memory = image(CODE, MemoryPermissions::READ_EXECUTE);
        let mut cold = DbtEngine::new(64 * 1024).unwrap();
        let mut profile = Hybrid::start(path.clone(), false).unwrap();
        assert!(
            profile
                .hints
                .take()
                .unwrap()
                .recv_timeout(WAIT)
                .unwrap()
                .is_empty()
        );
        cold.hybrid = Some(profile);
        for _ in 0..2 {
            cold.get_or_compile_block(ENTRY, &memory, MAX_BLOCK_INSTRUCTIONS)
                .unwrap();
        }
        drop(cold);
        let mut warm = DbtEngine::new(64 * 1024).unwrap();
        let mut profile = Hybrid::start(path.clone(), warm.integer_regions).unwrap();
        profile.pending = profile.hints.take().unwrap().recv_timeout(WAIT).unwrap();
        assert_eq!(profile.pending.len(), 1);
        warm.hybrid = Some(profile);
        // A separate budget key starts speculation without consuming the full block.
        warm.get_or_compile_block(ENTRY, &memory, 1).unwrap();
        let profile = warm.hybrid.as_mut().unwrap();
        let (rip, block) = profile.results.recv_timeout(WAIT).unwrap();
        profile.ready.insert(rip, block);
        let mut cpu = CpuState::new(ENTRY, 0);
        assert_eq!(
            warm.run(&mut cpu, &mut memory, MAX_BLOCK_INSTRUCTIONS)
                .exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.get(Register::Rax), 42);
        assert!(warm.hybrid.as_ref().unwrap().ready.is_empty());
        assert_eq!(warm.hybrid.as_ref().unwrap().queued, 1);
        assert_eq!(warm.hybrid.as_ref().unwrap().reused, 1);
        memory.write_u32_bypass(ENTRY + 1, 43).unwrap();
        let mut cpu = CpuState::new(ENTRY, 0);
        assert_eq!(
            warm.run(&mut cpu, &mut memory, MAX_BLOCK_INSTRUCTIONS)
                .exit_reason,
            ExitReason::Halt
        );
        assert_eq!(cpu.get(Register::Rax), 43);
        assert_eq!(warm.metrics.blocks_invalidated, 1);
        drop(warm);
        fs::remove_file(path).unwrap();
    }
}
