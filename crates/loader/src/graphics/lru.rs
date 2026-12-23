// SPDX-License-Identifier: GPL-3.0-or-later

// Least-recently-used map for the process-local graphics caches.
//
// The PSO, plan, numeric and early-outcome caches used to evict the
// lexicographically smallest key (`BTreeMap::pop_first`). That is cheap
// but blind to recency: an entry that is hit on every enumeration pass
// can be dropped because its key happens to sort first, while a
// never-reused key survives. This map keeps insertion/hit order in a
// side index and always evicts the least recently used entry instead.
//
// Cost: a hit moves its key to the back of the order index, which is a
// `BTreeMap` remove + insert (`O(log n)`), matching the lookup cost of
// the `BTreeMap` these caches used before. Entries are capped in the
// thousands, so that is a handful of comparisons per hit.

use std::borrow::Borrow;

pub(crate) struct Lru<K, V> {
    /// Key -> (recency stamp, value). `order` maps the same stamps back
    /// to keys, so the LRU key is `order.first_key_value()`.
    entries: BTreeMap<K, (u64, V)>,
    order: BTreeMap<u64, K>,
    next: u64,
}

impl<K: Ord + Clone, V> Lru<K, V> {
    pub(crate) const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            order: BTreeMap::new(),
            next: 1,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.entries.contains_key(key)
    }

    /// Looks `key` up without changing its recency.
    pub(crate) fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.entries.get(key).map(|(_, value)| value)
    }

    /// Looks `key` up and marks it most recently used.
    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.touch(key);
        self.entries.get(key).map(|(_, value)| value)
    }

    /// Mutable [`Lru::get`].
    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.touch(key);
        self.entries.get_mut(key).map(|(_, value)| value)
    }

    /// Inserts or replaces `key`, marking it most recently used, and
    /// returns the replaced value.
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let stamp = self.allocate_stamp();
        match self.entries.insert(key.clone(), (stamp, value)) {
            Some((old_stamp, old_value)) => {
                self.order.remove(&old_stamp);
                self.order.insert(stamp, key);
                Some(old_value)
            }
            None => {
                self.order.insert(stamp, key);
                None
            }
        }
    }

    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let stamp = self.entries.get(key)?.0;
        let (_, value) = self.entries.remove(key)?;
        self.order.remove(&stamp);
        Some(value)
    }

    /// Removes and returns the least recently used entry.
    pub(crate) fn pop_lru(&mut self) -> Option<(K, V)> {
        let (_, key) = self.order.pop_first()?;
        let (_, value) = self.entries.remove(&key)?;
        Some((key, value))
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.next = 1;
    }

    fn touch<Q>(&mut self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if !self.entries.contains_key(key) {
            return;
        }
        let stamp = self.allocate_stamp();
        // `allocate_stamp` renumbers every entry at the counter's wrap, which
        // changes this key's stamp: read it back afterwards, or the removal
        // below drops a different key from the eviction index and strands this
        // one in `entries` where `pop_lru` can never reach it.
        let Some((stored, old_stamp)) = self
            .entries
            .get_key_value(key)
            .map(|(stored, &(stamp, _))| (stored.clone(), stamp))
        else {
            return;
        };
        if let Some(entry) = self.entries.get_mut(key) {
            entry.0 = stamp;
        }
        self.order.remove(&old_stamp);
        self.order.insert(stamp, stored);
    }

    /// Next monotonic recency stamp. The counter cannot realistically
    /// wrap (one increment per cache hit/insert), but a wrapped stamp
    /// would collide in `order` and silently drop a key from the
    /// eviction index, so a wrap renumbers every live entry instead.
    fn allocate_stamp(&mut self) -> u64 {
        if self.next == u64::MAX {
            self.renumber();
        }
        let stamp = self.next;
        self.next += 1;
        stamp
    }

    #[cold]
    fn renumber(&mut self) {
        let mut ordered: Vec<(u64, K)> = self
            .order
            .iter()
            .map(|(stamp, key)| (*stamp, key.clone()))
            .collect();
        ordered.sort_unstable_by_key(|(stamp, _)| *stamp);
        self.order.clear();
        self.next = 1;
        for (_, key) in ordered {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.0 = self.next;
                self.order.insert(self.next, key);
                self.next += 1;
            }
        }
    }
}

impl<K: Ord + Clone, V> Default for Lru<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod lru_tests {
    use super::Lru;

    fn keys(lru: &mut Lru<Vec<u8>, u32>) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some((key, _)) = lru.pop_lru() {
            out.push(key);
        }
        out
    }

    #[test]
    fn lru_evicts_least_recently_used_not_lexicographic_first() {
        let mut lru = Lru::new();
        // "a" sorts first but is the hottest key; "z" sorts last but is
        // never touched again. The old pop_first eviction would drop "a".
        for (key, value) in [(b"a".to_vec(), 1), (b"m".to_vec(), 2), (b"z".to_vec(), 3)] {
            lru.insert(key, value);
        }
        for _ in 0..4 {
            assert_eq!(lru.get(b"a".as_slice()), Some(&1));
        }
        assert_eq!(lru.get(b"m".as_slice()), Some(&2));
        // "a" was hot, but "m"'s later lookup makes it the most recent:
        // eviction follows recency, not key order.
        assert_eq!(lru.pop_lru(), Some((b"z".to_vec(), 3)));
        assert_eq!(lru.pop_lru(), Some((b"a".to_vec(), 1)));
        assert_eq!(lru.pop_lru(), Some((b"m".to_vec(), 2)));
    }

    #[test]
    fn peek_does_not_refresh_recency_and_insert_replacement_does() {
        let mut lru = Lru::new();
        lru.insert(b"first".to_vec(), 1);
        lru.insert(b"second".to_vec(), 2);
        assert_eq!(lru.peek(b"first".as_slice()), Some(&1));
        // A peek leaves "first" least recent.
        assert_eq!(lru.pop_lru(), Some((b"first".to_vec(), 1)));
        lru.insert(b"third".to_vec(), 3);
        // Replacing "second" refreshes it above "third".
        lru.insert(b"second".to_vec(), 20);
        assert_eq!(lru.pop_lru(), Some((b"third".to_vec(), 3)));
        assert_eq!(lru.pop_lru(), Some((b"second".to_vec(), 20)));
        assert!(lru.pop_lru().is_none());
    }

    #[test]
    fn a_touch_at_stamp_exhaustion_keeps_every_key_evictable() {
        use std::collections::BTreeSet;
        let mut lru = Lru::new();
        // Gapped stamps, as a long-lived cache has after many evictions and
        // inserts. Touching "a" exhausts the counter and renumbers every
        // entry: its old stamp (3) now names a different entry's rank.
        for (key, stamp) in [
            (b"a".to_vec(), 3u64),
            (b"e".to_vec(), 10),
            (b"f".to_vec(), 20),
            (b"g".to_vec(), 30),
        ] {
            lru.entries.insert(key.clone(), (stamp, 0u32));
            lru.order.insert(stamp, key);
        }
        lru.next = u64::MAX;
        assert_eq!(lru.get(b"a".as_slice()), Some(&0));
        assert_eq!(
            lru.order.values().cloned().collect::<BTreeSet<_>>(),
            lru.entries.keys().cloned().collect::<BTreeSet<_>>(),
            "the eviction index must name every live key exactly once"
        );
        let mut evicted = 0;
        while lru.pop_lru().is_some() {
            evicted += 1;
        }
        assert_eq!(evicted, 4, "a stranded entry is never evicted");
    }

    #[test]
    fn remove_and_clear_keep_the_order_index_consistent() {
        let mut lru = Lru::new();
        lru.insert(b"a".to_vec(), 1);
        lru.insert(b"b".to_vec(), 2);
        lru.insert(b"c".to_vec(), 3);
        assert_eq!(lru.remove(b"b".as_slice()), Some(2));
        assert_eq!(lru.remove(b"b".as_slice()), None);
        assert_eq!(keys(&mut lru), vec![b"a".to_vec(), b"c".to_vec()]);
        lru.insert(b"d".to_vec(), 4);
        lru.clear();
        assert!(lru.is_empty());
        lru.insert(b"e".to_vec(), 5);
        assert_eq!(lru.pop_lru(), Some((b"e".to_vec(), 5)));
    }
}
