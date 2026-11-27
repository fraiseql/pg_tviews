//! A map bounded by the bytes its values take: past its budget, the least
//! recently used entries go first. For values whose size varies by orders of
//! magnitude (kept plans), where a count bound says nothing about memory.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

/// Entries keyed by `K`, each with its size in bytes, holding at most `budget`
/// bytes but for the one entry last inserted.
pub struct SizedLru<K, V> {
    entries: HashMap<K, Entry<V>>,
    /// Last use → key: the first is the least recently used.
    order: BTreeMap<u64, K>,
    tick: u64,
    total: usize,
    budget: usize,
}

struct Entry<V> {
    value: V,
    bytes: usize,
    used: u64,
}

impl<K: Eq + Hash + Clone, V: Clone> SizedLru<K, V> {
    /// An empty map holding at most `budget` bytes.
    #[must_use]
    pub fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            total: 0,
            budget,
        }
    }

    const fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// The value for `key`, now the most recently used.
    pub fn get(&mut self, key: &K) -> Option<V> {
        let tick = self.next_tick();
        let entry = self.entries.get_mut(key)?;
        self.order.remove(&entry.used);
        entry.used = tick;
        self.order.insert(tick, key.clone());
        Some(entry.value.clone())
    }

    /// Remember `value` for `key`, taking `bytes`, as the most recently used,
    /// and return the values evicted to stay within the budget (the caller drops
    /// them). An entry larger than the budget alone stays until the next insert.
    pub fn insert(&mut self, key: K, value: V, bytes: usize) -> Vec<V> {
        let mut evicted: Vec<V> = self.remove(&key).into_iter().collect();
        let tick = self.next_tick();
        self.order.insert(tick, key.clone());
        self.entries.insert(
            key,
            Entry {
                value,
                bytes,
                used: tick,
            },
        );
        self.total += bytes;
        evicted.extend(self.evict_but(tick));
        evicted
    }

    /// Record that `key`'s value now takes `bytes`, and return the values
    /// evicted to stay within the budget (never `key`'s).
    pub fn resize(&mut self, key: &K, bytes: usize) -> Vec<V> {
        let Some(entry) = self.entries.get_mut(key) else {
            return Vec::new();
        };
        self.total = self.total - entry.bytes + bytes;
        entry.bytes = bytes;
        let used = entry.used;
        self.evict_but(used)
    }

    /// Hold at most `budget` bytes from the next insert or resize on.
    pub const fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
    }

    /// The bytes the entries take.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.total
    }

    /// How many entries it holds.
    #[must_use]
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// Forget the entries `keep` does not keep, returning their values.
    pub fn retain(&mut self, keep: impl Fn(&K) -> bool) -> Vec<V> {
        let gone: Vec<K> = self.entries.keys().filter(|k| !keep(k)).cloned().collect();
        gone.iter().filter_map(|k| self.remove(k)).collect()
    }

    /// Forget `key`, returning its value.
    fn remove(&mut self, key: &K) -> Option<V> {
        let entry = self.entries.remove(key)?;
        self.order.remove(&entry.used);
        self.total -= entry.bytes;
        Some(entry.value)
    }

    /// Evict the least recently used entries but the one last used at `keep`
    /// until the budget holds.
    fn evict_but(&mut self, keep: u64) -> Vec<V> {
        let mut evicted = Vec::new();
        while self.total > self.budget {
            let Some(oldest) = self
                .order
                .iter()
                .find(|&(&used, _)| used != keep)
                .map(|(_, key)| key.clone())
            else {
                break;
            };
            evicted.extend(self.remove(&oldest));
        }
        evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_evicts_the_least_recently_used_first() {
        let mut lru = SizedLru::new(30);
        assert!(lru.insert("a", 1, 10).is_empty());
        assert!(lru.insert("b", 2, 10).is_empty());
        assert!(lru.insert("c", 3, 10).is_empty());
        assert_eq!(lru.insert("d", 4, 10), vec![1]);
        assert_eq!(lru.get(&"a"), None);
        assert_eq!(lru.total(), 30);
    }

    #[test]
    fn a_use_keeps_an_entry() {
        let mut lru = SizedLru::new(30);
        lru.insert("a", 1, 10);
        lru.insert("b", 2, 10);
        lru.insert("c", 3, 10);
        assert_eq!(lru.get(&"a"), Some(1));
        assert_eq!(lru.insert("d", 4, 10), vec![2]);
        assert_eq!(lru.get(&"a"), Some(1));
    }

    #[test]
    fn it_evicts_until_the_budget_holds() {
        let mut lru = SizedLru::new(30);
        lru.insert("a", 1, 10);
        lru.insert("b", 2, 10);
        lru.insert("c", 3, 10);
        assert_eq!(lru.insert("big", 9, 25), vec![1, 2, 3]);
        assert_eq!((lru.count(), lru.total()), (1, 25));
    }

    #[test]
    fn an_entry_larger_than_the_budget_stays_alone() {
        let mut lru = SizedLru::new(30);
        lru.insert("a", 1, 10);
        assert_eq!(lru.insert("huge", 9, 50), vec![1]);
        assert_eq!(lru.get(&"huge"), Some(9));
        assert_eq!(lru.insert("b", 2, 10), vec![9]);
    }

    #[test]
    fn a_resize_counts_and_evicts_others() {
        let mut lru = SizedLru::new(30);
        lru.insert("a", 1, 10);
        lru.insert("b", 2, 10);
        assert_eq!(lru.resize(&"b", 25), vec![1]);
        assert_eq!((lru.count(), lru.total()), (1, 25));
        assert!(lru.resize(&"gone", 99).is_empty());
    }

    #[test]
    fn retain_forgets_the_others() {
        let mut lru = SizedLru::new(30);
        lru.insert("a", 1, 10);
        lru.insert("b", 2, 10);
        assert_eq!(lru.retain(|k| *k == "b"), vec![1]);
        assert_eq!((lru.count(), lru.total(), lru.get(&"b")), (1, 10, Some(2)));
    }

    #[test]
    fn inserting_a_key_again_replaces_it() {
        let mut lru = SizedLru::new(30);
        lru.insert("a", 1, 10);
        assert_eq!(lru.insert("a", 2, 15), vec![1]);
        assert_eq!((lru.get(&"a"), lru.count(), lru.total()), (Some(2), 1, 15));
    }
}
