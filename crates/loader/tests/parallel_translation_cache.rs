// SPDX-License-Identifier: GPL-3.0-or-later

//! Isolated concurrent cache witnesses using original guest source bytes and
//! immutable native ARM64 JIT blocks. The production DBT is not attached.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::Duration;
use xenora_loader::{Arm64Assembler, GuestMemory, JitMemory, MemoryError, MemoryPermissions};

#[path = "../src/parallel/translation_cache.rs"]
mod translation_cache;
use translation_cache::{
    CacheError, CodeChange, CodeRange, Publication, TranslationCache, TranslationKey,
};

const CODE: u64 = 0x1ffd;
const OTHER: u64 = 0x3000;
const TIMEOUT: Duration = Duration::from_secs(5);
// mov eax, 7; ret. Its immediate crosses a guest page boundary.
const FIRST: [u8; 6] = [0xb8, 7, 0, 0, 0, 0xc3];
// mov eax, 9; ret.
const SECOND: [u8; 6] = [0xb8, 9, 0, 0, 0, 0xc3];

fn key(rip: u64, instruction_limit: usize) -> TranslationKey {
    TranslationKey {
        rip,
        instruction_limit,
    }
}

fn image() -> Mutex<GuestMemory> {
    let mut memory = GuestMemory::new();
    for base in [0x1000, 0x2000, 0x3000] {
        memory
            .map_region(base, 0x1000, MemoryPermissions::READ_WRITE_EXECUTE)
            .unwrap();
    }
    memory.write_bytes(CODE, &FIRST).unwrap();
    memory.write_bytes(OTHER, &SECOND).unwrap();
    Mutex::new(memory)
}

fn fetch(memory: &Mutex<GuestMemory>, rip: u64, len: usize) -> Result<Box<[u8]>, MemoryError> {
    let memory = memory.lock().unwrap();
    (0..len)
        .map(|offset| {
            let address = rip
                .checked_add(offset as u64)
                .ok_or(MemoryError::Overflow)?;
            memory.fetch_instruction_byte(address)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_boxed_slice)
}

// This fixture uses the established JIT allocator and assembler. Each
// payload owns its native mapping for the entire read lease. The miniature
// translation below covers only the original MOV/RET fixture, not the DBT.
struct NativeBlock(JitMemory);

impl NativeBlock {
    fn compile(source: &[u8]) -> Self {
        assert_eq!(source[0], 0xb8);
        assert_eq!(source[5], 0xc3);
        let immediate = u32::from_le_bytes(source[1..5].try_into().unwrap());
        let mut assembler = Arm64Assembler::new();
        assembler.movz_64(0, u16::try_from(immediate).unwrap(), 0);
        assembler.ret();
        let mut jit = JitMemory::new(4096).unwrap();
        assert_eq!(
            jit.emit_block(assembler.instructions()).unwrap(),
            jit.as_ptr()
        );
        Self(jit)
    }

    fn run(&self) -> u64 {
        // SAFETY: this test only publishes original MOVZ X0; RET blocks through
        // JitMemory's cache-maintenance API. No mutable JIT reference exists.
        let entry: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(self.0.as_ptr()) };
        unsafe { entry() }
    }
}

fn publish(
    cache: &TranslationCache<NativeBlock>,
    memory: &Mutex<GuestMemory>,
    key: TranslationKey,
) {
    let candidate = cache.prepare(key, || fetch(memory, key.rip, 6)).unwrap();
    let block = NativeBlock::compile(candidate.source());
    assert_eq!(candidate.publish(block), Ok(Publication::Published));
}

fn run(
    cache: &TranslationCache<NativeBlock>,
    memory: &Mutex<GuestMemory>,
    key: TranslationKey,
) -> Result<Option<u64>, CacheError<MemoryError>> {
    cache.with_readonly(key, |rip, len| fetch(memory, rip, len), NativeBlock::run)
}

#[test]
fn simultaneous_native_read_leases_exclude_code_mutation_then_republish() {
    let cache = TranslationCache::new(4, 24).unwrap();
    let memory = image();
    let block = key(CODE, 2);
    publish(&cache, &memory, block);

    thread::scope(|scope| {
        let (entered, both_entered) = mpsc::channel();
        let (release_first, first_release) = mpsc::channel();
        let (release_second, second_release) = mpsc::channel();
        let mut readers = Vec::new();
        for release in [first_release, second_release] {
            let entered = entered.clone();
            let cache = &cache;
            let memory = &memory;
            readers.push(scope.spawn(move || {
                cache.with_readonly(
                    block,
                    |rip, len| fetch(memory, rip, len),
                    |translation| {
                        assert_eq!(translation.run(), 7);
                        entered.send(()).unwrap();
                        release.recv_timeout(TIMEOUT).unwrap();
                        translation.run()
                    },
                )
            }));
        }
        // Both callbacks must hold a read lease at the same time.
        both_entered.recv_timeout(TIMEOUT).unwrap();
        both_entered.recv_timeout(TIMEOUT).unwrap();
        let (about_to_write, writer_started) = mpsc::channel();
        let (changed, writer_changed) = mpsc::channel();
        let cache_ref = &cache;
        let memory_ref = &memory;
        let writer = scope.spawn(move || {
            about_to_write.send(()).unwrap();
            cache_ref.mutate_code(
                CodeChange::Range(CodeRange::new(CODE + 1, 4).unwrap()),
                || {
                    memory_ref
                        .lock()
                        .unwrap()
                        .write_bytes(CODE + 1, &42u32.to_le_bytes())?;
                    changed.send(()).unwrap();
                    Ok::<_, MemoryError>(())
                },
            )
        });
        writer_started.recv_timeout(TIMEOUT).unwrap();
        assert!(matches!(
            writer_changed.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        let mut readers = readers.into_iter();
        release_first.send(()).unwrap();
        assert_eq!(readers.next().unwrap().join().unwrap(), Ok(Some(7)));
        assert!(matches!(
            writer_changed.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release_second.send(()).unwrap();
        assert_eq!(readers.next().unwrap().join().unwrap(), Ok(Some(7)));
        writer_changed.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(writer.join().unwrap(), Ok(()));
    });

    assert_eq!(run(&cache, &memory, block), Ok(None));
    publish(&cache, &memory, block);
    assert_eq!(run(&cache, &memory, block), Ok(Some(42)));
}

#[test]
fn compiler_cannot_publish_a_ticket_after_guest_bytes_change() {
    let memory = image();
    let cache = TranslationCache::new(4, 24).unwrap();
    let block = key(CODE, 2);
    let old = cache.prepare(block, || fetch(&memory, CODE, 6)).unwrap();
    let compiled = NativeBlock::compile(old.source());
    thread::scope(|scope| {
        let mutation = scope.spawn(|| {
            cache.mutate_code(
                CodeChange::Range(CodeRange::new(CODE + 1, 4).unwrap()),
                || {
                    memory
                        .lock()
                        .unwrap()
                        .write_bytes(CODE + 1, &42u32.to_le_bytes())
                },
            )
        });
        assert_eq!(mutation.join().unwrap(), Ok(()));
    });
    assert_eq!(old.publish(compiled), Err(CacheError::StaleCandidate));
    assert_eq!(run(&cache, &memory, block), Ok(None));
    publish(&cache, &memory, block);
    assert_eq!(run(&cache, &memory, block), Ok(Some(42)));
}

#[test]
fn two_workers_compiling_same_key_publish_one_payload() {
    let cache = TranslationCache::new(1, 6).unwrap();
    let memory = image();
    let block = key(CODE, 2);
    let first = cache.prepare(block, || fetch(&memory, CODE, 6)).unwrap();
    let second = cache.prepare(block, || fetch(&memory, CODE, 6)).unwrap();
    let (first_result, second_result) = thread::scope(|scope| {
        let compile = |candidate: translation_cache::Candidate<'_, NativeBlock>| {
            let payload = NativeBlock::compile(candidate.source());
            candidate.publish(payload)
        };
        let a = scope.spawn(move || compile(first));
        let b = scope.spawn(move || compile(second));
        (a.join().unwrap(), b.join().unwrap())
    });
    assert!(matches!(
        (first_result, second_result),
        (
            Ok(Publication::Published),
            Ok(Publication::AlreadyPublished)
        ) | (
            Ok(Publication::AlreadyPublished),
            Ok(Publication::Published)
        )
    ));
    assert_eq!(run(&cache, &memory, block), Ok(Some(7)));
}

#[test]
fn overlapping_change_retires_all_key_variants_and_preserves_disjoint_entry() {
    let cache = TranslationCache::new(4, 24).unwrap();
    let memory = image();
    let original = key(CODE, 2);
    let variant = key(CODE, 3);
    let other = key(OTHER, 2);
    for block in [original, variant, other] {
        publish(&cache, &memory, block);
    }
    // Rewrite only a byte on the second page of the first block.
    cache
        .mutate_code(
            CodeChange::Range(CodeRange::new(0x2000, 1).unwrap()),
            || memory.lock().unwrap().write_bytes(0x2000, &[0]),
        )
        .unwrap();
    assert_eq!(run(&cache, &memory, original), Ok(None));
    assert_eq!(run(&cache, &memory, variant), Ok(None));
    assert_eq!(run(&cache, &memory, other), Ok(Some(9)));
    cache
        .mutate_code(CodeChange::EntireAddressSpace, || {
            *memory.lock().unwrap() = GuestMemory::new();
            Ok::<_, Infallible>(())
        })
        .unwrap();
    assert_eq!(run(&cache, &memory, other), Ok(None));
}

#[test]
fn untracked_source_change_and_fetch_fault_are_explicit() {
    let memory = image();
    let cache = TranslationCache::new(1, 6).unwrap();
    let block = key(CODE, 2);
    publish(&cache, &memory, block);
    // Deliberately violate the mutation-gate contract. The byte check must
    // still reject this entry; the execution closure must never run.
    memory.lock().unwrap().write_bytes(CODE + 1, &[42]).unwrap();
    assert_eq!(
        cache.with_readonly(
            block,
            |rip, len| fetch(&memory, rip, len),
            |_| panic!("stale execution")
        ),
        Err::<Option<()>, _>(CacheError::SourceMismatch)
    );
    let mut no_execute = GuestMemory::new();
    no_execute
        .map_region(0x1000, 0x1000, MemoryPermissions::READ_EXECUTE)
        .unwrap();
    no_execute
        .map_region(0x2000, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    *memory.lock().unwrap() = no_execute;
    assert_eq!(
        run(&cache, &memory, block),
        Err(CacheError::Memory(MemoryError::PermissionViolation {
            address: 0x2000,
            required: "execute"
        }))
    );
    *memory.lock().unwrap() = GuestMemory::new();
    assert_eq!(
        run(&cache, &memory, block),
        Err(CacheError::Memory(MemoryError::UnmappedAddress(CODE)))
    );
}

fn bytes(data: &[u8]) -> Result<Box<[u8]>, Infallible> {
    Ok(data.into())
}

#[test]
fn bounds_and_failed_mutation_do_not_leave_stale_entries() {
    assert!(matches!(
        TranslationCache::<u32>::new(0, 8),
        Err(CacheError::InvalidCapacity)
    ));
    let cache = TranslationCache::new(2, 3).unwrap();
    let a = key(0x1000, 1);
    let b = key(0x2000, 1);
    assert!(matches!(
        cache.prepare(key(0x1000, 0), || bytes(&[1])),
        Err(CacheError::InvalidKey)
    ));
    assert!(matches!(
        cache.prepare(a, || bytes(&[])),
        Err(CacheError::InvalidSource)
    ));
    assert!(matches!(
        cache.prepare(a, || bytes(&[1, 2, 3, 4])),
        Err(CacheError::Capacity)
    ));
    assert!(matches!(
        cache.prepare(key(u64::MAX, 1), || bytes(&[1, 2])),
        Err(CacheError::RangeOverflow)
    ));
    assert_eq!(CodeRange::new(0, 0), Err(CacheError::InvalidSource));
    assert_eq!(CodeRange::new(u64::MAX, 2), Err(CacheError::RangeOverflow));

    let ticket = cache.prepare(a, || bytes(&[1, 2])).unwrap();
    assert_eq!(ticket.publish(7), Ok(Publication::Published));
    assert_eq!(
        cache.prepare(b, || bytes(&[3, 4])).unwrap().publish(9),
        Err(CacheError::Capacity)
    );
    let stale = cache.prepare(b, || bytes(&[3])).unwrap();
    assert_eq!(
        cache.mutate_code(
            CodeChange::Range(CodeRange::new(a.rip, 1).unwrap()),
            || Err::<(), _>("write refused")
        ),
        Err(CacheError::Memory("write refused"))
    );
    assert_eq!(stale.publish(9), Err(CacheError::StaleCandidate));
    assert_eq!(
        cache.with_readonly(a, |_, _| bytes(&[1, 2]), |_| panic!("retired entry")),
        Ok::<Option<()>, _>(None)
    );
    assert_eq!(
        cache.prepare(b, || bytes(&[3, 4])).unwrap().publish(9),
        Ok(Publication::Published)
    );
    assert_eq!(
        cache.with_readonly(b, |_, _| bytes(&[3, 4]), |value| *value),
        Ok(Some(9))
    );

    let entry_limited = TranslationCache::new(1, 4).unwrap();
    assert_eq!(
        entry_limited.prepare(a, || bytes(&[1])).unwrap().publish(7),
        Ok(Publication::Published)
    );
    assert_eq!(
        entry_limited.prepare(b, || bytes(&[2])).unwrap().publish(9),
        Err(CacheError::Capacity)
    );
}

struct RetirementProbe {
    cache: Weak<TranslationCache<RetirementProbe>>,
    observed: mpsc::Sender<Result<Option<()>, CacheError<Infallible>>>,
}

impl Drop for RetirementProbe {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.upgrade() {
            let result = cache.with_readonly(key(CODE, 1), |_, _| bytes(&[1]), |_| ());
            let _ = self.observed.send(result);
        }
    }
}

#[test]
fn retired_payloads_are_dropped_after_releasing_the_gate_even_during_unwind() {
    for abort_mutation in [false, true] {
        let cache = Arc::new(TranslationCache::new(1, 1).unwrap());
        let (observed, retired) = mpsc::channel();
        let probe = RetirementProbe {
            cache: Arc::downgrade(&cache),
            observed,
        };
        cache
            .prepare(key(CODE, 1), || bytes(&[1]))
            .unwrap()
            .publish(probe)
            .unwrap();
        let worker = thread::spawn(move || {
            std::panic::catch_unwind(|| {
                cache.mutate_code(CodeChange::EntireAddressSpace, || {
                    assert!(!abort_mutation, "simulate interrupted mutation");
                    Ok::<_, Infallible>(())
                })
            })
        });
        // A destructor that ran while the gate was still held would deadlock.
        // Fail after a bounded wait instead of joining a stuck thread.
        let expected = if abort_mutation {
            Err(CacheError::Poisoned)
        } else {
            Ok(None)
        };
        assert_eq!(retired.recv_timeout(TIMEOUT).unwrap(), expected);
        assert_eq!(worker.join().unwrap().is_err(), abort_mutation);
    }
}
