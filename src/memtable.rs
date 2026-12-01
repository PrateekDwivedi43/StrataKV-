//! In-memory write buffer.
//!
//! The [`MemTable`] trait is what the database depends on; [`BTreeMemTable`] is the
//! first implementation. A skip list or other structure can replace it without
//! touching the database code.
//!
//! Every write is stored as a new *version* keyed by `(user_key, sequence)`.
//! Entries sort by user key ascending, then sequence **descending**, so the first
//! entry at or after `(key, read_sequence)` is the newest version visible at
//! `read_sequence`. Deletes are tombstone versions, never physical removals.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Bound;

use crate::error::Result;

/// What a version of a key holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A value. May be empty; an empty value is not a delete.
    Put(Vec<u8>),
    /// A tombstone.
    Delete,
}

/// One version of one key, as returned by [`MemTable::snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemTableEntry {
    pub key: Vec<u8>,
    pub sequence: u64,
    pub entry: Entry,
}

/// Result of looking a key up in a single MemTable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The newest visible version is a value.
    Found(Vec<u8>),
    /// The newest visible version is a tombstone: the key is deleted, and older
    /// storage layers must not be consulted.
    Deleted,
    /// No visible version here; older storage layers (future SSTables) must be
    /// consulted.
    NotFound,
}

/// Fixed per-entry cost added to key and value bytes by the memory estimate:
/// roughly two `Vec` headers (48), the sequence (8), the enum tag and padding (8).
pub const ENTRY_OVERHEAD: usize = 64;

/// Estimated memory cost of one entry. Used for both accounting and pre-checks.
pub fn estimated_entry_size(key_len: usize, value_len: usize) -> usize {
    key_len
        .saturating_add(value_len)
        .saturating_add(ENTRY_OVERHEAD)
}

/// Receives one version from [`MemTable::for_each`]: key, sequence and entry.
pub type Visitor<'a> = dyn FnMut(&[u8], u64, &Entry) -> Result<()> + 'a;

/// Ordered in-memory store of key versions.
///
/// Implementations are not internally synchronized; the database wraps them in a
/// lock. Callers must supply strictly increasing sequence numbers.
pub trait MemTable: Send + Sync {
    /// Record a value for `key` at `sequence`.
    fn put(&mut self, sequence: u64, key: &[u8], value: &[u8]);

    /// Record a tombstone for `key` at `sequence`.
    fn delete(&mut self, sequence: u64, key: &[u8]);

    /// Newest version of `key` with sequence `<= read_sequence`.
    fn get(&self, key: &[u8], read_sequence: u64) -> Lookup;

    /// Approximate heap bytes held (see [`ENTRY_OVERHEAD`]). Not exact.
    fn approximate_memory_usage(&self) -> usize;

    /// Number of stored versions (not distinct keys).
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Highest sequence number stored, if any.
    fn max_sequence(&self) -> Option<u64>;

    /// Copy of all versions ordered by key ascending, then sequence descending.
    fn snapshot(&self) -> Vec<MemTableEntry>;

    /// Pass every version to `visit`, in the order of
    /// [`snapshot`](Self::snapshot), stopping at the first error.
    ///
    /// The default implementation goes through `snapshot`; implementations
    /// should override it to avoid copying the whole table.
    fn for_each(&self, visit: &mut Visitor<'_>) -> Result<()> {
        for version in self.snapshot() {
            visit(&version.key, version.sequence, &version.entry)?;
        }
        Ok(())
    }
}

/// [`MemTable`] backed by a `BTreeMap`.
#[derive(Debug, Default)]
pub struct BTreeMemTable {
    map: BTreeMap<(Vec<u8>, Reverse<u64>), Entry>,
    memory: usize,
    max_sequence: Option<u64>,
}

impl BTreeMemTable {
    pub fn new() -> Self {
        Self::default()
    }

    fn insert(&mut self, sequence: u64, key: &[u8], entry: Entry) {
        let value_len = match &entry {
            Entry::Put(value) => value.len(),
            Entry::Delete => 0,
        };
        let added = estimated_entry_size(key.len(), value_len);
        if let Some(previous) = self.map.insert((key.to_vec(), Reverse(sequence)), entry) {
            // Same (key, sequence) twice should not happen; keep accounting honest.
            let previous_len = match previous {
                Entry::Put(value) => value.len(),
                Entry::Delete => 0,
            };
            self.memory = self
                .memory
                .saturating_sub(estimated_entry_size(key.len(), previous_len));
        }
        self.memory = self.memory.saturating_add(added);
        self.max_sequence = Some(self.max_sequence.map_or(sequence, |m| m.max(sequence)));
    }
}

impl MemTable for BTreeMemTable {
    fn put(&mut self, sequence: u64, key: &[u8], value: &[u8]) {
        self.insert(sequence, key, Entry::Put(value.to_vec()));
    }

    fn delete(&mut self, sequence: u64, key: &[u8]) {
        self.insert(sequence, key, Entry::Delete);
    }

    fn get(&self, key: &[u8], read_sequence: u64) -> Lookup {
        let start = (key.to_vec(), Reverse(read_sequence));
        match self
            .map
            .range((Bound::Included(start), Bound::Unbounded))
            .next()
        {
            Some(((found_key, _), entry)) if found_key.as_slice() == key => match entry {
                Entry::Put(value) => Lookup::Found(value.clone()),
                Entry::Delete => Lookup::Deleted,
            },
            _ => Lookup::NotFound,
        }
    }

    fn approximate_memory_usage(&self) -> usize {
        self.memory
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn max_sequence(&self) -> Option<u64> {
        self.max_sequence
    }

    fn for_each(&self, visit: &mut Visitor<'_>) -> Result<()> {
        for ((key, Reverse(sequence)), entry) in &self.map {
            visit(key, *sequence, entry)?;
        }
        Ok(())
    }

    fn snapshot(&self) -> Vec<MemTableEntry> {
        self.map
            .iter()
            .map(|((key, Reverse(sequence)), entry)| MemTableEntry {
                key: key.clone(),
                sequence: *sequence,
                entry: entry.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATEST: u64 = u64::MAX;

    #[test]
    fn put_then_get() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"k", b"v");
        assert_eq!(table.get(b"k", LATEST), Lookup::Found(b"v".to_vec()));
        assert_eq!(table.get(b"missing", LATEST), Lookup::NotFound);
    }

    #[test]
    fn newer_version_wins_and_older_stays_visible_to_older_reads() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"k", b"old");
        table.put(5, b"k", b"new");
        assert_eq!(table.get(b"k", LATEST), Lookup::Found(b"new".to_vec()));
        assert_eq!(table.get(b"k", 4), Lookup::Found(b"old".to_vec()));
        assert_eq!(table.get(b"k", 5), Lookup::Found(b"new".to_vec()));
        assert_eq!(table.get(b"k", 0), Lookup::NotFound);
    }

    #[test]
    fn delete_is_a_tombstone_that_shadows_older_values() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"k", b"v");
        table.delete(2, b"k");
        assert_eq!(table.get(b"k", LATEST), Lookup::Deleted);
        assert_eq!(table.get(b"k", 1), Lookup::Found(b"v".to_vec()));
        assert_eq!(table.len(), 2, "tombstones are stored, not removed");
        table.put(3, b"k", b"back");
        assert_eq!(table.get(b"k", LATEST), Lookup::Found(b"back".to_vec()));
    }

    #[test]
    fn delete_of_unknown_key_is_still_recorded() {
        let mut table = BTreeMemTable::new();
        table.delete(1, b"ghost");
        assert_eq!(table.get(b"ghost", LATEST), Lookup::Deleted);
    }

    #[test]
    fn empty_key_and_empty_value_are_valid_and_distinct_from_delete() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"", b"");
        assert_eq!(table.get(b"", LATEST), Lookup::Found(Vec::new()));
        table.put(2, b"x", b"");
        assert_eq!(table.get(b"x", LATEST), Lookup::Found(Vec::new()));
    }

    #[test]
    fn get_does_not_leak_into_neighbouring_keys() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"b", b"1");
        table.put(2, b"bb", b"2");
        assert_eq!(table.get(b"a", LATEST), Lookup::NotFound);
        assert_eq!(table.get(b"ba", LATEST), Lookup::NotFound);
        assert_eq!(table.get(b"c", LATEST), Lookup::NotFound);
    }

    #[test]
    fn snapshot_is_ordered_by_key_then_descending_sequence() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"b", b"b1");
        table.put(2, b"a", b"a2");
        table.delete(3, b"b");
        table.put(4, b"a", b"a4");

        let order: Vec<(Vec<u8>, u64)> = table
            .snapshot()
            .into_iter()
            .map(|e| (e.key, e.sequence))
            .collect();
        assert_eq!(
            order,
            vec![
                (b"a".to_vec(), 4),
                (b"a".to_vec(), 2),
                (b"b".to_vec(), 3),
                (b"b".to_vec(), 1),
            ]
        );
    }

    #[test]
    fn for_each_matches_the_snapshot_and_stops_at_an_error() {
        /// Uses the trait's default `for_each`.
        struct Copying(BTreeMemTable);
        impl MemTable for Copying {
            fn put(&mut self, s: u64, k: &[u8], v: &[u8]) {
                self.0.put(s, k, v)
            }
            fn delete(&mut self, s: u64, k: &[u8]) {
                self.0.delete(s, k)
            }
            fn get(&self, k: &[u8], s: u64) -> Lookup {
                self.0.get(k, s)
            }
            fn approximate_memory_usage(&self) -> usize {
                self.0.approximate_memory_usage()
            }
            fn len(&self) -> usize {
                self.0.len()
            }
            fn max_sequence(&self) -> Option<u64> {
                self.0.max_sequence()
            }
            fn snapshot(&self) -> Vec<MemTableEntry> {
                self.0.snapshot()
            }
        }

        let mut table = BTreeMemTable::new();
        table.put(1, b"b", b"1");
        table.put(2, b"a", b"2");
        table.delete(3, b"b");
        let collect = |table: &dyn MemTable| {
            let mut seen = Vec::new();
            table
                .for_each(&mut |key, sequence, entry| {
                    seen.push(MemTableEntry {
                        key: key.to_vec(),
                        sequence,
                        entry: entry.clone(),
                    });
                    Ok(())
                })
                .unwrap();
            seen
        };
        let expected = table.snapshot();
        assert_eq!(collect(&table), expected);
        let copying = Copying(table);
        assert_eq!(collect(&copying), expected);

        for table in [&copying as &dyn MemTable, &copying.0] {
            let mut calls = 0;
            let result = table.for_each(&mut |_, _, _| {
                calls += 1;
                Err(crate::Error::ShuttingDown)
            });
            assert!(result.is_err());
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn memory_accounting_grows_with_data_and_tracks_max_sequence() {
        let mut table = BTreeMemTable::new();
        assert_eq!(table.approximate_memory_usage(), 0);
        assert_eq!(table.max_sequence(), None);
        table.put(7, b"key", b"value");
        assert_eq!(table.approximate_memory_usage(), estimated_entry_size(3, 5));
        table.delete(9, b"key");
        assert_eq!(
            table.approximate_memory_usage(),
            estimated_entry_size(3, 5) + estimated_entry_size(3, 0)
        );
        assert_eq!(table.max_sequence(), Some(9));
    }

    #[test]
    fn duplicate_key_and_sequence_replaces_and_corrects_accounting() {
        let mut table = BTreeMemTable::new();
        table.put(1, b"k", b"long-value");
        table.put(1, b"k", b"v");
        assert_eq!(table.len(), 1);
        assert_eq!(table.approximate_memory_usage(), estimated_entry_size(1, 1));
    }
}
