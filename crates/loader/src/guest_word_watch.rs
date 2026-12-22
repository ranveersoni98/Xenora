// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in diagnostic that logs bounded transitions of watched guest words.
//!
//! `XENORA_GUEST_WORD_WATCH` holds comma-separated guest virtual addresses,
//! each optionally suffixed with `:u32` or `:u64` (the default is `u64`).
//! After every interpreted guest instruction the watched words are sampled
//! and a value change is logged with the instruction RIP and the current
//! TEB (`GS` base), for example:
//!
//! ```text
//! [guest-word] va=0x157129230 old=0x2 new=0x0 teb=0x7ff6c000 rip=0x1a2b3c4
//! ```
//!
//! The diagnostic is off unless the variable is set and non-empty. Output
//! is bounded twice: `XENORA_GUEST_WORD_WATCH_CAP` limits records per
//! watched address (default 64) and `XENORA_GUEST_WORD_WATCH_TOTAL` limits
//! records for the whole process (default 256). Both caps accept decimal
//! or `0x` hexadecimal. Sampling is lock-free (one atomic per watched
//! word); only an emitted record takes the stderr lock, so an armed run
//! pays for the reads of its watched words per instruction and nothing
//! else.
//!
//! Coverage is the instructions stepped through [`crate::cpu::Interpreter`]
//! (the interpreter engine). Accesses performed by translated DBT blocks,
//! including the shared-semantics instructions they run directly through
//! `x86_exec::execute`, are not sampled. Covering those needs a hook in the
//! guest memory access path (`memory_parts/access.rs`) or the DBT helpers
//! (`dbt_parts/runtime.rs`), which this change does not touch.

use crate::memory::GuestMemory;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};

/// Watched addresses kept from one spec. Further entries are reported and
/// dropped so a mistaken paste cannot arm an unbounded poll.
const MAX_WATCHED_WORDS: usize = 64;
const DEFAULT_PER_ADDRESS_CAP: usize = 64;
const DEFAULT_TOTAL_CAP: usize = 256;

/// Width of one watched word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordWidth {
    U32,
    U64,
}

impl WordWidth {
    fn read(self, memory: &GuestMemory, address: u64) -> Option<u64> {
        match self {
            Self::U32 => memory.read_u32(address).ok().map(u64::from),
            Self::U64 => memory.read_u64(address).ok(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchedWord {
    address: u64,
    width: WordWidth,
}

/// The accepted words of one spec plus the entries it rejected and how many
/// valid entries the address limit dropped.
#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedSpec {
    words: Vec<WatchedWord>,
    rejected: Vec<String>,
    truncated: usize,
}

impl ParsedSpec {
    /// Whether this spec arms a watch at all.
    fn is_armed(&self) -> bool {
        !self.words.is_empty()
    }
}

fn parse_width(raw: Option<&str>) -> Option<WordWidth> {
    let Some(raw) = raw else {
        return Some(WordWidth::U64);
    };
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("u32") || raw == "32" {
        Some(WordWidth::U32)
    } else if raw.eq_ignore_ascii_case("u64") || raw == "64" {
        Some(WordWidth::U64)
    } else {
        None
    }
}

fn parse_address(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let hex = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    if hex.is_empty() {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// Parse one `XENORA_GUEST_WORD_WATCH` spec. Invalid entries are collected
/// instead of rejecting the whole list, so one typo cannot silently disable
/// the watches that did parse. A duplicate address keeps its first width.
fn parse_spec(raw: &str) -> ParsedSpec {
    let mut parsed = ParsedSpec::default();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (address, width) = match entry.split_once(':') {
            Some((address, width)) => (address, parse_width(Some(width))),
            None => (entry, parse_width(None)),
        };
        let Some(address) = parse_address(address) else {
            parsed.rejected.push(entry.to_owned());
            continue;
        };
        let Some(width) = width else {
            parsed.rejected.push(entry.to_owned());
            continue;
        };
        let word = WatchedWord { address, width };
        if parsed
            .words
            .iter()
            .any(|watched| watched.address == address)
        {
            continue;
        }
        if parsed.words.len() == MAX_WATCHED_WORDS {
            parsed.truncated += 1;
            continue;
        }
        parsed.words.push(word);
    }
    parsed
}

fn parse_cap(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| {
            let raw = raw.trim();
            let (digits, radix) = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                Some(hex) => (hex, 16),
                None => (raw, 10),
            };
            usize::from_str_radix(digits, radix).ok()
        })
        .unwrap_or(default)
}

/// One bounded diagnostic record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Transition {
        address: u64,
        old: u64,
        new: u64,
        rip: u64,
        teb: u64,
    },
    AddressCapReached {
        address: u64,
    },
    TotalCapReached,
}

fn render(event: &Event) -> String {
    match event {
        Event::Transition {
            address,
            old,
            new,
            rip,
            teb,
        } => format!(
            "[guest-word] va={address:#x} old={old:#x} new={new:#x} teb={teb:#x} rip={rip:#x}"
        ),
        Event::AddressCapReached { address } => {
            format!("[guest-word] address-cap-reached va={address:#x}")
        }
        Event::TotalCapReached => "[guest-word] total-cap-reached".to_owned(),
    }
}

/// `0` = no baseline yet, `1` = one sampler is storing it, `2` = `last` holds
/// a real baseline. The intermediate state keeps a concurrent sampler from
/// reading `last` before it is written.
const BASELINE_INIT: u8 = 1;
const BASELINE_READY: u8 = 2;

/// Ensure `entry` has a baseline, initialising it from `value` when this
/// caller wins the race. Returns whether a baseline was already available
/// before this sample.
fn baseline_ready(entry: &Entry, value: u64) -> bool {
    match entry.baseline.load(std::sync::atomic::Ordering::Acquire) {
        BASELINE_READY => true,
        BASELINE_INIT => false,
        _ => {
            if entry
                .baseline
                .compare_exchange(
                    0,
                    BASELINE_INIT,
                    std::sync::atomic::Ordering::Acquire,
                    std::sync::atomic::Ordering::Acquire,
                )
                .is_ok()
            {
                entry.last.store(value, Relaxed);
                entry
                    .baseline
                    .store(BASELINE_READY, std::sync::atomic::Ordering::Release);
            }
            false
        }
    }
}

struct Entry {
    word: WatchedWord,
    /// The last value this watch attributed a transition to.
    last: AtomicU64,
    /// Whether `last` holds a real baseline. A first sample stores the
    /// baseline instead of logging a transition from zero.
    baseline: AtomicU8,
    logged: AtomicUsize,
    cap_reported: AtomicBool,
}

struct WordWatch {
    entries: Vec<Entry>,
    per_address_cap: usize,
    remaining: AtomicUsize,
    total_reported: AtomicBool,
}

impl WordWatch {
    fn new(words: &[WatchedWord], per_address_cap: usize, total_cap: usize) -> Self {
        Self {
            entries: words
                .iter()
                .map(|&word| Entry {
                    word,
                    last: AtomicU64::new(0),
                    baseline: AtomicU8::new(0),
                    logged: AtomicUsize::new(0),
                    cap_reported: AtomicBool::new(false),
                })
                .collect(),
            per_address_cap,
            remaining: AtomicUsize::new(total_cap),
            total_reported: AtomicBool::new(false),
        }
    }

    /// Store a baseline for every watched word that has none yet. Called on
    /// interpreter construction so a change made by the first instruction is
    /// not mistaken for the baseline.
    fn note_baseline(&self, memory: &GuestMemory) {
        for entry in &self.entries {
            let Some(value) = entry.word.width.read(memory, entry.word.address) else {
                continue;
            };
            baseline_ready(entry, value);
        }
    }

    /// Sample the watched words and emit a record for each value change.
    /// `rip` is the guest instruction that just ran and `teb` the thread's
    /// TEB (`GS` base).
    fn poll_with(&self, memory: &GuestMemory, rip: u64, teb: u64, mut emit: impl FnMut(Event)) {
        for entry in &self.entries {
            let Some(value) = entry.word.width.read(memory, entry.word.address) else {
                continue;
            };
            if !baseline_ready(entry, value) {
                continue;
            }
            let mut last = entry.last.load(Relaxed);
            while last != value {
                match entry
                    .last
                    .compare_exchange_weak(last, value, Relaxed, Relaxed)
                {
                    Ok(_) => {
                        self.record(entry, last, value, rip, teb, &mut emit);
                        break;
                    }
                    Err(observed) => last = observed,
                }
            }
        }
    }

    fn record(
        &self,
        entry: &Entry,
        old: u64,
        new: u64,
        rip: u64,
        teb: u64,
        emit: &mut impl FnMut(Event),
    ) {
        let under_address_cap = entry
            .logged
            .fetch_update(Relaxed, Relaxed, |logged| {
                (logged < self.per_address_cap).then_some(logged + 1)
            })
            .is_ok();
        if !under_address_cap {
            if !entry.cap_reported.swap(true, Relaxed) {
                emit(Event::AddressCapReached {
                    address: entry.word.address,
                });
            }
            return;
        }
        let Some(left) = self
            .remaining
            .fetch_update(Relaxed, Relaxed, |left| left.checked_sub(1))
            .ok()
        else {
            if !self.total_reported.swap(true, Relaxed) {
                emit(Event::TotalCapReached);
            }
            return;
        };
        emit(Event::Transition {
            address: entry.word.address,
            old,
            new,
            rip,
            teb,
        });
        if left == 1 && !self.total_reported.swap(true, Relaxed) {
            emit(Event::TotalCapReached);
        }
    }
}

fn watch() -> Option<&'static WordWatch> {
    static WATCH: OnceLock<Option<WordWatch>> = OnceLock::new();
    WATCH
        .get_or_init(|| {
            let raw = std::env::var("XENORA_GUEST_WORD_WATCH").ok()?;
            let parsed = parse_spec(&raw);
            for entry in &parsed.rejected {
                eprintln!("[guest-word] ignored invalid entry={entry}");
            }
            if parsed.truncated != 0 {
                eprintln!(
                    "[guest-word] ignored {} entries beyond the {MAX_WATCHED_WORDS}-address limit",
                    parsed.truncated
                );
            }
            if !parsed.is_armed() {
                return None;
            }
            let per_address_cap =
                parse_cap("XENORA_GUEST_WORD_WATCH_CAP", DEFAULT_PER_ADDRESS_CAP);
            let total_cap = parse_cap("XENORA_GUEST_WORD_WATCH_TOTAL", DEFAULT_TOTAL_CAP);
            eprintln!(
                "[guest-word] armed words={} per-address-cap={per_address_cap} total-cap={total_cap}",
                parsed.words.len()
            );
            if per_address_cap == 0 || total_cap == 0 {
                return None;
            }
            Some(WordWatch::new(&parsed.words, per_address_cap, total_cap))
        })
        .as_ref()
}

/// Whether `XENORA_GUEST_WORD_WATCH` armed at least one watched word.
pub(crate) fn enabled() -> bool {
    watch().is_some()
}

/// Store baselines for watched words that have none. Cheap and inert when
/// the diagnostic is disabled.
pub(crate) fn note_baseline(memory: &GuestMemory) {
    if let Some(watch) = watch() {
        watch.note_baseline(memory);
    }
}

/// Sample the watched words after one interpreted guest instruction.
pub(crate) fn poll(memory: &GuestMemory, rip: u64, teb: u64) {
    if let Some(watch) = watch() {
        watch.poll_with(memory, rip, teb, |event| eprintln!("{}", render(&event)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryPermissions;

    const BASE: u64 = 0x1_0000;

    fn memory(words: &[(u64, u64)]) -> GuestMemory {
        let mut memory = GuestMemory::new();
        memory
            .map_region(BASE, 0x10_000, MemoryPermissions::READ_WRITE)
            .expect("watch region");
        for &(address, value) in words {
            memory.write_u64(address, value).expect("seed word");
        }
        memory
    }

    fn u32_word(address: u64) -> WatchedWord {
        WatchedWord {
            address,
            width: WordWidth::U32,
        }
    }

    fn u64_word(address: u64) -> WatchedWord {
        WatchedWord {
            address,
            width: WordWidth::U64,
        }
    }

    #[test]
    fn parses_addresses_widths_prefixes_and_duplicates() {
        let parsed =
            parse_spec("0x157129230, 1571c0f10:u32,0X1571C0F10:u64,0x157129230:u32,zzz,0x1:u16,");
        assert_eq!(
            parsed.words,
            vec![u64_word(0x157129230), u32_word(0x1571c0f10)]
        );
        assert_eq!(parsed.rejected, vec!["zzz", "0x1:u16"]);
        assert_eq!(parsed.truncated, 0);
    }

    #[test]
    fn bare_address_defaults_to_u64_and_first_width_wins() {
        let parsed = parse_spec("0x1000,0x1000:u32");
        assert_eq!(parsed.words, vec![u64_word(0x1000)]);
        assert!(parsed.rejected.is_empty());
    }

    #[test]
    fn empty_spec_arms_nothing() {
        let parsed = parse_spec("  ,  ");
        assert!(!parsed.is_armed());
        assert!(parsed.words.is_empty());
    }

    #[test]
    fn address_limit_truncates_instead_of_growing() {
        let spec = (0..MAX_WATCHED_WORDS + 3)
            .map(|index| format!("{:#x}", BASE + index as u64 * 8))
            .collect::<Vec<_>>()
            .join(",");
        let parsed = parse_spec(&spec);
        assert_eq!(parsed.words.len(), MAX_WATCHED_WORDS);
        assert_eq!(parsed.truncated, 3);
    }

    #[test]
    fn logs_only_changes_with_the_expected_fields() {
        let address = BASE + 8;
        let mut memory = memory(&[(address, 2)]);
        let watch = WordWatch::new(&[u64_word(address)], 8, 16);
        watch.note_baseline(&memory);
        memory.write_u64(address, 0).expect("owner release");

        let mut events = Vec::new();
        watch.poll_with(&memory, 0x1a2b3c4, 0x7ff6c000, |event| events.push(event));
        assert_eq!(
            events,
            vec![Event::Transition {
                address,
                old: 2,
                new: 0,
                rip: 0x1a2b3c4,
                teb: 0x7ff6c000,
            }]
        );

        // An unchanged word logs nothing.
        events.clear();
        watch.poll_with(&memory, 0x1a2b3c5, 0x7ff6c000, |event| events.push(event));
        assert!(events.is_empty());
    }

    #[test]
    fn per_address_cap_bounds_one_hot_word() {
        let address = BASE;
        let mut memory = memory(&[(address, 0)]);
        let watch = WordWatch::new(&[u64_word(address)], 2, 100);
        watch.note_baseline(&memory);

        let mut events = Vec::new();
        for step in 1..=5u64 {
            memory.write_u64(address, step).expect("write word");
            watch.poll_with(&memory, step, 0x10, |event| events.push(event));
        }
        let transitions = events
            .iter()
            .filter(|event| matches!(event, Event::Transition { .. }))
            .count();
        assert_eq!(transitions, 2);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::AddressCapReached { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn total_cap_bounds_many_words() {
        let first = BASE;
        let second = BASE + 8;
        let mut memory = memory(&[(first, 0), (second, 0)]);
        let watch = WordWatch::new(&[u64_word(first), u64_word(second)], 10, 5);
        watch.note_baseline(&memory);

        let mut events = Vec::new();
        for step in 1..=4u64 {
            memory.write_u64(first, step).expect("first");
            memory.write_u64(second, step).expect("second");
            watch.poll_with(&memory, step, 0x20, |event| events.push(event));
        }
        let transitions = events
            .iter()
            .filter(|event| matches!(event, Event::Transition { .. }))
            .count();
        assert_eq!(transitions, 5);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::TotalCapReached))
                .count(),
            1
        );
    }

    #[test]
    fn u32_watch_reads_only_four_bytes() {
        let address = BASE;
        let memory = memory(&[(address, 0x1122_3344_5566_7788)]);
        let watch = WordWatch::new(&[u32_word(address)], 8, 16);
        watch.note_baseline(&memory);

        let mut events = Vec::new();
        watch.poll_with(&memory, 1, 2, |event| events.push(event));
        assert!(events.is_empty());

        let mut changed = memory;
        changed
            .write_u32(address, 0xaabb_ccdd)
            .expect("write low word");
        watch.poll_with(&changed, 3, 4, |event| events.push(event));
        assert_eq!(
            events,
            vec![Event::Transition {
                address,
                old: 0x5566_7788,
                new: 0xaabb_ccdd,
                rip: 3,
                teb: 4,
            }]
        );
    }

    #[test]
    fn unreadable_word_is_skipped_without_faulting() {
        let memory = GuestMemory::new();
        let watch = WordWatch::new(&[u64_word(BASE)], 8, 16);
        let mut events = Vec::new();
        watch.poll_with(&memory, 1, 2, |event| events.push(event));
        assert!(events.is_empty());
    }

    #[test]
    fn rendered_transition_matches_the_documented_shape() {
        let event = Event::Transition {
            address: 0x157129230,
            old: 2,
            new: 0,
            rip: 0x1a2b3c4,
            teb: 0x7ff6c000,
        };
        assert_eq!(
            render(&event),
            "[guest-word] va=0x157129230 old=0x2 new=0x0 teb=0x7ff6c000 rip=0x1a2b3c4"
        );
    }
}
