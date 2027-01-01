// SPDX-License-Identifier: GPL-3.0-or-later

//! Hash-gated engagement detection for the account-picker callback.
//!
//! Registration in the event hub's listener list does not establish that
//! a frame reached the window or the callback ran. Xenora's
//! scheduler already walks that list for a diagnostic; this module is the
//! reusable, testable form, with the part the diagnostic lacks: the walk is
//! gated by the title build's hash, so per-build offsets are only used on
//! the build they were taken from, and an unknown build degrades to "not
//! engaged" instead of reading unrelated addresses.
//!
//! Structure walked (from the reference analysis of the Series X build):
//!
//! - the hub global holds a pointer to the hub;
//! - hub `+0x20` is the bucket array, `+0x28` the bucket count;
//! - bucket `event % count` holds the first node;
//! - a node has the event id at `+0`, its listener list at `+8` and the next
//!   node at `+0x28`;
//! - a listener has the callback at `+8` and the next listener at `+0x10`.
//!
//! Both walks are bounded ([`WALK_LIMIT`] each) and stop on a self-cycle.
//! Any unreadable word, overflowing address or malformed count ends the walk
//! as not engaged: with an untrustworthy structure, "engaged" cannot be
//! claimed.
//!
//! The offsets are reference-derived and not verified on Xbox hardware.
//! Detection is a diagnostic input only; nothing here changes title state.

use crate::memory::GuestMemory;

/// Nodes or listeners one walk may visit.
pub const WALK_LIMIT: usize = 256;

/// Image base the known layout's RVAs are relative to.
pub const DEFAULT_IMAGE_BASE: u64 = 0x1_5000_0000;

/// Identifies a title build by the prefix of its executable hash.
///
/// The prefix is compared case-insensitively against the start of the hex
/// hash, so a full hash matches too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildId {
    /// Lowercase hex prefix of the executable's BLAKE3.
    pub prefix: &'static str,
}

impl BuildId {
    /// Whether `hash_hex` names this build. An optional `0x` prefix and
    /// surrounding whitespace are ignored.
    pub fn matches(&self, hash_hex: &str) -> bool {
        let hash = hash_hex.trim();
        let hash = hash
            .strip_prefix("0x")
            .or_else(|| hash.strip_prefix("0X"))
            .unwrap_or(hash);
        hash.as_bytes()
            .get(..self.prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(self.prefix.as_bytes()))
    }
}

/// Series X 1.0.2.1: first 16 hex digits of the executable's BLAKE3.
pub const SERIES_X_1_0_2_1: BuildId = BuildId {
    prefix: "b99f876b74d4a77f",
};

/// Per-build addresses of the engagement structures, as RVAs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngagementLayout {
    /// The build the RVAs were taken from.
    pub build: BuildId,
    /// RVA of the global that holds the hub pointer.
    pub hub_rva: u64,
    /// RVA of the account-picker callback.
    pub callback_rva: u64,
    /// UI event id the callback is registered for.
    pub event: u32,
}

impl EngagementLayout {
    /// Absolute addresses for a title mapped at `image_base`.
    ///
    /// Wrapping addition: a nonsensical base cannot panic, it just produces
    /// addresses the walk then fails to read as (not engaged).
    pub fn resolve(&self, image_base: u64) -> EngagementTarget {
        EngagementTarget {
            hub: image_base.wrapping_add(self.hub_rva),
            callback: image_base.wrapping_add(self.callback_rva),
            event: self.event,
        }
    }
}

/// The layouts Xenora knows. An unknown build has no entry and is never
/// walked.
pub const KNOWN_LAYOUTS: &[EngagementLayout] = &[
    SERIES_LAYOUT,
    // The alternate executable references the same hub and event at
    // RVA 0x2355d72 and materializes the callback at RVA 0x2355fe3.
    // Restrict the inferred listener layout to the exact observed file.
    EngagementLayout {
        build: BuildId {
            prefix: "3b883e745b6af347fe61f164fab4c47022e450a647863838c27c68bde8d7864b",
        },
        ..SERIES_LAYOUT
    },
];

const SERIES_LAYOUT: EngagementLayout = EngagementLayout {
    build: SERIES_X_1_0_2_1,
    hub_rva: 0x7f00518,
    callback_rva: 0x2355ef0,
    event: 0xe,
};

/// Absolute engagement addresses for one run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngagementTarget {
    /// Address of the global holding the hub pointer.
    pub hub: u64,
    /// Address of the account-picker callback.
    pub callback: u64,
    /// UI event id.
    pub event: u32,
}

/// The target for the build named by `build_hash_hex` mapped at
/// `image_base`, or `None` for a build Xenora does not know.
pub fn target_for_build(image_base: u64, build_hash_hex: &str) -> Option<EngagementTarget> {
    KNOWN_LAYOUTS
        .iter()
        .find(|layout| layout.build.matches(build_hash_hex))
        .map(|layout| layout.resolve(image_base))
}

/// Lowercase hex BLAKE3 of an executable's file bytes, the form
/// [`BuildId`] matches: 64 hex digits, no `0x` prefix.
pub fn build_hash_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let digest = crate::services::d3d12_device::slot86_blake3(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Whether the account picker is engaged in a run of a build named by
/// `build_hash_hex`: false when the build is unknown, whatever memory holds.
pub fn detect(words: &impl GuestWords, image_base: u64, build_hash_hex: &str) -> bool {
    target_for_build(image_base, build_hash_hex)
        .and_then(|target| walk(words, target))
        .unwrap_or(false)
}

/// Per-run observation history, independent of the live controller gate.
pub(crate) struct RegistrationWatch {
    target: EngagementTarget,
    seen: bool,
}

impl RegistrationWatch {
    pub(crate) fn new(base: u64, hash: &str) -> Option<Self> {
        Some(Self {
            target: target_for_build(base, hash)?,
            seen: false,
        })
    }

    /// Return current registration and whether this is its first observation.
    pub(crate) fn sample(&mut self, words: &impl GuestWords) -> (bool, bool) {
        let registered = walk(words, self.target) == Some(true);
        let first = registered && !self.seen;
        self.seen |= registered;
        (registered, first)
    }
}

/// The guest reads the walk needs, so it can be driven by synthetic memory
/// in tests as well as by [`GuestMemory`].
pub trait GuestWords {
    /// The 32-bit little-endian word at `address`, or `None` if unreadable.
    fn read_u32(&self, address: u64) -> Option<u32>;
    /// The 64-bit little-endian word at `address`, or `None` if unreadable.
    fn read_u64(&self, address: u64) -> Option<u64>;
}

impl GuestWords for GuestMemory {
    fn read_u32(&self, address: u64) -> Option<u32> {
        GuestMemory::read_u32(self, address).ok()
    }

    fn read_u64(&self, address: u64) -> Option<u64> {
        GuestMemory::read_u64(self, address).ok()
    }
}

/// The walk: `Some(true)` when the callback is registered for the event,
/// `Some(false)` when the structure was fully readable but did not hold it,
/// `None` when the structure could not be read or was malformed.
fn walk(words: &impl GuestWords, target: EngagementTarget) -> Option<bool> {
    let field = |base: u64, offset: u64| base.checked_add(offset);
    let hub = words.read_u64(target.hub)?;
    if hub == 0 {
        return None;
    }
    let buckets = words.read_u64(field(hub, 0x20)?)?;
    let count = words.read_u32(field(hub, 0x28)?)?;
    if buckets == 0 || count == 0 {
        return None;
    }
    let slot = u64::from(target.event % count).checked_mul(8)?;
    let mut node = words.read_u64(buckets.checked_add(slot)?)?;
    let mut listener = 0u64;
    for _ in 0..WALK_LIMIT {
        if node == 0 {
            break;
        }
        if words.read_u32(node)? == target.event {
            listener = words.read_u64(field(node, 8)?)?;
            break;
        }
        let next = words.read_u64(field(node, 0x28)?)?;
        if next == node {
            break;
        }
        node = next;
    }
    for _ in 0..WALK_LIMIT {
        if listener == 0 {
            break;
        }
        if words.read_u64(field(listener, 8)?)? == target.callback {
            return Some(true);
        }
        let next = words.read_u64(field(listener, 0x10)?)?;
        if next == listener {
            break;
        }
        listener = next;
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Sparse guest memory: only written bytes exist; anything else is
    /// unreadable, like an unmapped page.
    #[derive(Default)]
    struct Fake {
        bytes: HashMap<u64, u8>,
    }

    impl Fake {
        fn put(&mut self, address: u64, value: &[u8]) {
            for (i, byte) in value.iter().enumerate() {
                self.bytes.insert(address + i as u64, *byte);
            }
        }

        fn u32(&mut self, address: u64, value: u32) {
            self.put(address, &value.to_le_bytes());
        }

        fn u64(&mut self, address: u64, value: u64) {
            self.put(address, &value.to_le_bytes());
        }

        fn read<const N: usize>(&self, address: u64) -> Option<[u8; N]> {
            let mut out = [0u8; N];
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = *self.bytes.get(&address.checked_add(i as u64)?)?;
            }
            Some(out)
        }
    }

    impl GuestWords for Fake {
        fn read_u32(&self, address: u64) -> Option<u32> {
            self.read(address).map(u32::from_le_bytes)
        }

        fn read_u64(&self, address: u64) -> Option<u64> {
            self.read(address).map(u64::from_le_bytes)
        }
    }

    fn target() -> EngagementTarget {
        KNOWN_LAYOUTS[0].resolve(DEFAULT_IMAGE_BASE)
    }

    /// A hub with four buckets and one node for `event`, holding
    /// `callbacks` in its listener list.
    fn build_hub(fake: &mut Fake, target: EngagementTarget, event: u32, callbacks: &[u64]) {
        let hub = target.hub + 0x100;
        let buckets = hub + 0x200;
        fake.u64(target.hub, hub);
        fake.u64(hub + 0x20, buckets);
        fake.u64(hub + 0x28, 4);
        let node = hub + 0x300;
        fake.u64(buckets + u64::from(event % 4) * 8, node);
        fake.u32(node, event);
        let mut previous = 0;
        for (i, callback) in callbacks.iter().enumerate() {
            let listener = hub + 0x400 + i as u64 * 0x20;
            fake.u64(listener + 8, *callback);
            if i == 0 {
                fake.u64(node + 8, listener);
            } else {
                fake.u64(previous + 0x10, listener);
            }
            previous = listener;
        }
    }

    #[test]
    fn registration_reports_once_even_after_a_missing_sample() {
        assert!(RegistrationWatch::new(DEFAULT_IMAGE_BASE, "unknown").is_none());
        let mut watch =
            RegistrationWatch::new(DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix).unwrap();
        let missing = Fake::default();
        let mut present = Fake::default();
        let t = target();
        build_hub(&mut present, t, t.event, &[t.callback]);
        assert_eq!(watch.sample(&missing), (false, false));
        assert_eq!(watch.sample(&present), (true, true));
        assert_eq!(watch.sample(&present), (true, false));
        assert_eq!(watch.sample(&missing), (false, false));
        assert_eq!(watch.sample(&present), (true, false));
    }

    #[test]
    fn build_hash_is_lowercase_blake3_hex() {
        let hash = build_hash_hex(b"abc");
        assert_eq!(
            hash,
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        assert_eq!(hash.len(), 64);
        assert!(
            hash.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_ne!(build_hash_hex(b"abd"), hash);
    }

    #[test]
    fn build_gate_matches_only_known_prefixes() {
        let cases = [
            ("b99f876b74d4a77f", true),
            ("b99f876b74d4a77f0123456789abcdef", true),
            ("B99F876B74D4A77F", true),
            ("  0xb99f876b74d4a77f  ", true),
            ("b99f876b74d4a77", false),
            ("", false),
            ("0000000000000000", false),
            ("b99f876b74d4a77e", false),
        ];
        for (hash, expected) in cases {
            assert_eq!(SERIES_X_1_0_2_1.matches(hash), expected, "hash={hash:?}");
        }
    }

    #[test]
    fn alternate_build_requires_full_hash_and_relocates() {
        let hash = "3b883e745b6af347fe61f164fab4c47022e450a647863838c27c68bde8d7864b";
        assert_eq!(target_for_build(0x150000000, &hash[..16]), None);
        assert_eq!(
            target_for_build(0x150000000, hash),
            Some(EngagementTarget {
                hub: 0x157f00518,
                callback: 0x152355ef0,
                event: 14,
            })
        );
    }

    #[test]
    fn target_resolves_against_the_image_base() {
        let target = target();
        assert_eq!(target.hub, DEFAULT_IMAGE_BASE + 0x7f00518);
        assert_eq!(target.callback, DEFAULT_IMAGE_BASE + 0x2355ef0);
        assert_eq!(target.event, 0xe);
        assert_eq!(
            target_for_build(DEFAULT_IMAGE_BASE, "b99f876b74d4a77f"),
            Some(target)
        );
        assert_eq!(
            target_for_build(DEFAULT_IMAGE_BASE, "deadbeefdeadbeef"),
            None
        );
    }

    #[test]
    fn unknown_build_degrades_to_false() {
        let mut fake = Fake::default();
        let target = target();
        build_hub(&mut fake, target, target.event, &[target.callback]);
        // The same memory is engaged for the known build...
        assert!(detect(&fake, DEFAULT_IMAGE_BASE, "b99f876b74d4a77f"));
        // ...and never walked for an unknown one.
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, "0000000000000000"));
    }

    #[test]
    fn bucket_count_excludes_the_adjacent_word() {
        let mut fake = Fake::default();
        let target = target();
        build_hub(&mut fake, target, target.event, &[target.callback]);
        fake.u32(target.hub + 0x100 + 0x2c, 1);
        assert_eq!(walk(&fake, target), Some(true));
    }

    #[test]
    fn registered_callback_is_engaged() {
        let mut fake = Fake::default();
        let target = target();
        build_hub(
            &mut fake,
            target,
            target.event,
            &[0x1111, target.callback, 0x2222],
        );
        assert!(detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));
    }

    #[test]
    fn other_event_or_callback_is_not_engaged() {
        // Callback registered for another event.
        let mut fake = Fake::default();
        let target = target();
        build_hub(
            &mut fake,
            target,
            target.event + 1,
            &[0x1111, target.callback],
        );
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));

        // Event registered, but not the callback.
        let mut fake = Fake::default();
        build_hub(&mut fake, target, target.event, &[0x1111, 0x2222]);
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));
    }

    fn assert_not_engaged(setup: impl Fn(&mut Fake, EngagementTarget)) {
        let mut fake = Fake::default();
        setup(&mut fake, target());
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));
    }

    #[test]
    fn unreadable_structure_is_not_engaged() {
        // No hub global at all.
        assert_not_engaged(|_, _| {});
        // Hub pointer zero.
        assert_not_engaged(|fake, target| fake.u64(target.hub, 0));
        // Bucket array missing.
        assert_not_engaged(|fake, target| {
            fake.u64(target.hub, target.hub + 0x100);
            fake.u64(target.hub + 0x100 + 0x28, 4);
        });
        // Bucket count zero.
        assert_not_engaged(|fake, target| {
            fake.u64(target.hub, target.hub + 0x100);
            fake.u64(target.hub + 0x100 + 0x20, target.hub + 0x200);
        });
    }

    #[test]
    fn node_chain_is_bounded() {
        let mut fake = Fake::default();
        let target = target();
        let hub = target.hub + 0x100;
        let buckets = hub + 0x200;
        fake.u64(target.hub, hub);
        fake.u64(hub + 0x20, buckets);
        fake.u64(hub + 0x28, 4);
        // WALK_LIMIT nodes for other events, then one for the target event.
        let mut node = hub + 0x1000;
        fake.u64(buckets + u64::from(target.event % 4) * 8, node);
        for _ in 0..WALK_LIMIT as u64 + 1 {
            let next = node + 0x40;
            fake.u32(node, target.event + 1);
            fake.u64(node + 0x28, next);
            node = next;
        }
        // The event's node is one past the limit: not reached.
        fake.u32(node, target.event);
        let listener = node + 0x100;
        fake.u64(node + 8, listener);
        fake.u64(listener + 8, target.callback);
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));
    }

    #[test]
    fn cycles_end_the_walk() {
        let mut fake = Fake::default();
        let target = target();
        let hub = target.hub + 0x100;
        let buckets = hub + 0x200;
        fake.u64(target.hub, hub);
        fake.u64(hub + 0x20, buckets);
        fake.u64(hub + 0x28, 4);
        // Self-cycling node that never carries the event.
        let node = hub + 0x300;
        fake.u64(buckets + u64::from(target.event % 4) * 8, node);
        fake.u32(node, target.event + 1);
        fake.u64(node + 0x28, node);
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));

        // Self-cycling listener list that never carries the callback.
        fake.u32(node, target.event);
        let listener = hub + 0x400;
        fake.u64(node + 8, listener);
        fake.u64(listener + 8, 0x1234);
        fake.u64(listener + 0x10, listener);
        assert!(!detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));
    }

    #[test]
    fn bucket_index_is_event_modulo_count() {
        let mut fake = Fake::default();
        let target = target();
        let hub = target.hub + 0x100;
        let buckets = hub + 0x200;
        fake.u64(target.hub, hub);
        fake.u64(hub + 0x20, buckets);
        fake.u64(hub + 0x28, 3);
        let node = hub + 0x300;
        fake.u64(buckets + u64::from(target.event % 3) * 8, node);
        fake.u32(node, target.event);
        let listener = hub + 0x400;
        fake.u64(node + 8, listener);
        fake.u64(listener + 8, target.callback);
        assert!(detect(&fake, DEFAULT_IMAGE_BASE, SERIES_X_1_0_2_1.prefix));
    }
}
