//! Size-tiered compaction of age-adjacent tables.
//!
//! The strategy, its safety argument and its limits are described in
//! `docs/compaction.md`.
//!
//! # The invariant everything rests on
//!
//! Live tables form a list ordered by age, and their sequence ranges are disjoint
//! and increasing along it. Reads rely on this: the first table that knows a key
//! has its newest version. Compaction therefore only ever merges a **contiguous**
//! run of that list into **one** table that takes the run's place, so the output's
//! range lies inside the run's and the invariant is preserved.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::memtable::{Entry, MemTableEntry};
use crate::sstable::{SsTable, SsTableIter};

/// When and what to compact. All sizes are SSTable file sizes in bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionOptions {
    /// Fewest tables merged by a size-tiered compaction. Default 4; at least 2.
    pub min_tables: usize,
    /// Most tables merged at once. Bounds open iterators and therefore merge
    /// memory. Default 10; at least `min_tables`.
    pub max_tables_per_compaction: usize,
    /// Tables are "similar" while the largest is at most this multiple of the
    /// smallest. Default 2.0; at least 1.0.
    pub size_ratio: f64,
    /// Tables smaller than this count as this size, so that small tables are
    /// grouped together. Default 1 MiB.
    pub small_table_bytes: u64,
    /// Once there are more tables than this and no run is similar in size, the
    /// cheapest `min_tables` neighbours are merged anyway. Default 12; at least
    /// `min_tables`.
    pub max_tables: usize,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            min_tables: 4,
            max_tables_per_compaction: 10,
            size_ratio: 2.0,
            small_table_bytes: 1024 * 1024,
            max_tables: 12,
        }
    }
}

impl CompactionOptions {
    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        if self.min_tables < 2 {
            return Err("compaction min_tables must be at least 2".into());
        }
        if self.max_tables_per_compaction < self.min_tables {
            return Err("compaction max_tables_per_compaction is below min_tables".into());
        }
        if self.max_tables < self.min_tables {
            return Err("compaction max_tables is below min_tables".into());
        }
        if !(self.size_ratio.is_finite() && self.size_ratio >= 1.0) {
            return Err("compaction size_ratio must be a finite number, at least 1".into());
        }
        Ok(())
    }

    /// Choose the next run to compact. `sizes` lists the live tables oldest
    /// first; the result indexes into it. `None` means nothing needs doing.
    ///
    /// 1. Among maximal runs of similar-sized neighbours with at least
    ///    `min_tables` members (cut at `max_tables_per_compaction`), take the one
    ///    with the fewest total bytes, the oldest on a tie.
    /// 2. Otherwise, if there are more than `max_tables` tables, take the
    ///    `min_tables` neighbours with the fewest total bytes.
    pub fn pick(&self, sizes: &[u64]) -> Option<Range<usize>> {
        let total = |run: &Range<usize>| -> u128 {
            sizes[run.clone()].iter().map(|&s| u128::from(s)).sum()
        };
        let similar = (0..sizes.len()).filter_map(|start| {
            let effective = |i: usize| sizes[i].max(self.small_table_bytes).max(1);
            let (mut low, mut high) = (effective(start), effective(start));
            let mut end = start + 1;
            while end < sizes.len() && end - start < self.max_tables_per_compaction {
                let size = effective(end);
                let (next_low, next_high) = (low.min(size), high.max(size));
                if next_high as f64 > next_low as f64 * self.size_ratio {
                    break;
                }
                (low, high) = (next_low, next_high);
                end += 1;
            }
            (end - start >= self.min_tables).then_some(start..end)
        });
        if let Some(run) = similar.min_by_key(|run| (total(run), run.start)) {
            return Some(run);
        }
        if sizes.len() <= self.max_tables {
            return None;
        }
        (0..=sizes.len() - self.min_tables)
            .map(|start| start..start + self.min_tables)
            .min_by_key(|run| (total(run), run.start))
    }
}

/// What one compaction did. Byte counts are file sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompactionReport {
    pub input_tables: usize,
    /// `0` when every entry was discarded, otherwise `1`.
    pub output_tables: usize,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub entries_read: u64,
    pub entries_written: u64,
    /// Older versions dropped because a newer one was in the inputs.
    pub shadowed_versions_dropped: u64,
    /// Newest-version tombstones removed (only possible when the run includes the
    /// oldest table).
    pub tombstones_dropped: u64,
    /// Newest-version tombstones copied to the output.
    pub tombstones_retained: u64,
    /// Total size of all live tables just before publication, including the
    /// not-yet-published output: the peak table space this compaction needed.
    pub peak_table_bytes: u64,
    /// Wall-clock time of the whole compaction, including syncs and cleanup.
    pub duration: Duration,
}

/// Counts produced by [`merge`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeStats {
    pub(crate) entries_read: u64,
    pub(crate) entries_written: u64,
    pub(crate) shadowed_versions_dropped: u64,
    pub(crate) tombstones_dropped: u64,
    pub(crate) tombstones_retained: u64,
}

/// The head of one input, ordered so that a max-heap yields the smallest key
/// first and, for one key, the highest sequence first.
struct Head {
    entry: MemTableEntry,
    source: usize,
}

impl Head {
    fn rank(&self) -> (&[u8], std::cmp::Reverse<u64>) {
        (&self.entry.key, std::cmp::Reverse(self.entry.sequence))
    }
}

impl PartialEq for Head {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Head {}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Head {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: `BinaryHeap` is a max-heap.
        other.rank().cmp(&self.rank())
    }
}

/// One input being read, with the checks that it is what it claims to be.
struct Source<'a> {
    table: &'a SsTable,
    entries: SsTableIter<'a>,
    count: u64,
    last: Option<(Vec<u8>, u64)>,
}

impl Source<'_> {
    fn next(&mut self) -> Result<Option<MemTableEntry>> {
        let corrupt = |detail: &str| Error::corruption(self.table.path(), 0, detail);
        let Some(entry) = self.entries.next().transpose()? else {
            if self.count != self.table.properties().entry_count {
                return Err(corrupt(
                    "table holds a different number of entries than recorded",
                ));
            }
            return Ok(None);
        };
        // The reader checks order within a block; a merge also depends on order
        // across blocks.
        if let Some((key, sequence)) = &self.last {
            let ordered = entry.key > *key || (entry.key == *key && entry.sequence < *sequence);
            if !ordered {
                return Err(corrupt("entries are out of order across blocks"));
            }
        }
        match &mut self.last {
            Some((key, sequence)) => {
                key.clone_from(&entry.key);
                *sequence = entry.sequence;
            }
            None => self.last = Some((entry.key.clone(), entry.sequence)),
        }
        self.count += 1;
        Ok(Some(entry))
    }
}

/// Merge `tables`, passing to `emit` the newest version of every key, in key
/// order.
///
/// With `drop_tombstones`, keys whose newest version is a delete are omitted. That
/// is only safe when no table older than these inputs exists.
///
/// Memory: one decoded block per input plus one key, independent of table size.
/// Every input block is checksum-verified; any defect aborts the merge.
pub(crate) fn merge(
    tables: &[&SsTable],
    drop_tombstones: bool,
    mut emit: impl FnMut(&MemTableEntry) -> Result<()>,
) -> Result<MergeStats> {
    let mut sources: Vec<Source<'_>> = tables
        .iter()
        .map(|&table| Source {
            table,
            entries: table.iter(),
            count: 0,
            last: None,
        })
        .collect();
    let mut heads = BinaryHeap::with_capacity(sources.len());
    for (source, input) in sources.iter_mut().enumerate() {
        if let Some(entry) = input.next()? {
            heads.push(Head { entry, source });
        }
    }

    let mut stats = MergeStats::default();
    // Key and sequence of the newest version of the key being processed.
    let mut newest: Option<(Vec<u8>, u64)> = None;
    while let Some(Head { entry, source }) = heads.pop() {
        if let Some(next) = sources[source].next()? {
            heads.push(Head {
                entry: next,
                source,
            });
        }
        stats.entries_read += 1;

        if let Some((key, sequence)) = &newest {
            if *key == entry.key {
                if *sequence == entry.sequence {
                    return Err(Error::corruption(
                        sources[source].table.path(),
                        0,
                        "two tables hold the same key at the same sequence",
                    ));
                }
                stats.shadowed_versions_dropped += 1;
                continue;
            }
        }
        newest = Some((entry.key.clone(), entry.sequence));

        if entry.entry == Entry::Delete {
            if drop_tombstones {
                stats.tombstones_dropped += 1;
                continue;
            }
            stats.tombstones_retained += 1;
        }
        emit(&entry)?;
        stats.entries_written += 1;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sstable::{sst_path, SsTableBuilder, TableOptions};
    use std::path::Path;

    type Row = (&'static str, u64, Option<&'static str>);

    fn table(dir: &Path, number: u64, rows: &[Row]) -> SsTable {
        let path = sst_path(dir, number);
        // Tiny blocks, so that merging crosses many block boundaries.
        let options = TableOptions {
            block_bytes: 64,
            ..TableOptions::default()
        };
        let mut builder = SsTableBuilder::create_with(&path, options).unwrap();
        for &(key, sequence, value) in rows {
            let entry = value.map_or(Entry::Delete, |v| Entry::Put(v.into()));
            builder.add(key.as_bytes(), sequence, &entry).unwrap();
        }
        builder.finish().unwrap();
        SsTable::open(&path).unwrap()
    }

    fn run(tables: &[&SsTable], drop: bool) -> (Vec<(String, u64, Option<String>)>, MergeStats) {
        let mut out = Vec::new();
        let stats = merge(tables, drop, |e| {
            let value = match &e.entry {
                Entry::Put(v) => Some(String::from_utf8(v.clone()).unwrap()),
                Entry::Delete => None,
            };
            out.push((String::from_utf8(e.key.clone()).unwrap(), e.sequence, value));
            Ok(())
        })
        .unwrap();
        (out, stats)
    }

    fn inputs(dir: &Path) -> [SsTable; 3] {
        [
            table(
                dir,
                1,
                &[
                    ("a", 1, Some("a1")),
                    ("b", 2, Some("b2")),
                    ("d", 3, Some("d3")),
                ],
            ),
            table(
                dir,
                2,
                &[("a", 5, Some("a5")), ("a", 4, Some("a4")), ("b", 6, None)],
            ),
            table(
                dir,
                3,
                &[("", 9, Some("")), ("c", 7, None), ("d", 8, Some("d8"))],
            ),
        ]
    }

    fn row(key: &str, sequence: u64, value: Option<&str>) -> (String, u64, Option<String>) {
        (key.into(), sequence, value.map(Into::into))
    }

    #[test]
    fn keeps_the_newest_version_of_every_key_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let [x, y, z] = inputs(dir.path());
        // Input order must not matter.
        for tables in [[&x, &y, &z], [&z, &x, &y]] {
            let (out, stats) = run(&tables, false);
            assert_eq!(
                out,
                vec![
                    row("", 9, Some("")),
                    row("a", 5, Some("a5")),
                    row("b", 6, None),
                    row("c", 7, None),
                    row("d", 8, Some("d8")),
                ]
            );
            assert_eq!(
                stats,
                MergeStats {
                    entries_read: 9,
                    entries_written: 5,
                    shadowed_versions_dropped: 4,
                    tombstones_dropped: 0,
                    tombstones_retained: 2,
                }
            );
        }
    }

    #[test]
    fn dropping_tombstones_also_drops_what_they_hide() {
        let dir = tempfile::tempdir().unwrap();
        let [x, y, z] = inputs(dir.path());
        let (out, stats) = run(&[&x, &y, &z], true);
        let keys: Vec<&str> = out.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(keys, ["", "a", "d"], "b must not reappear as b2");
        assert_eq!(stats.tombstones_dropped, 2);
        assert_eq!(stats.tombstones_retained, 0);
    }

    #[test]
    fn identical_key_and_sequence_in_two_inputs_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let x = table(dir.path(), 1, &[("k", 5, Some("one"))]);
        let y = table(dir.path(), 2, &[("k", 5, Some("two"))]);
        let err = merge(&[&x, &y], false, |_| Ok(())).unwrap_err();
        assert!(err.is_corruption(), "{err}");
    }

    #[test]
    fn an_error_from_the_consumer_stops_the_merge() {
        let dir = tempfile::tempdir().unwrap();
        let [x, y, z] = inputs(dir.path());
        let mut calls = 0;
        let result = merge(&[&x, &y, &z], false, |_| {
            calls += 1;
            Err(Error::InvalidArgument("stop".into()))
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    fn options() -> CompactionOptions {
        CompactionOptions {
            min_tables: 3,
            max_tables_per_compaction: 5,
            size_ratio: 2.0,
            small_table_bytes: 10,
            max_tables: 6,
        }
    }

    #[test]
    fn picks_nothing_when_there_are_too_few_similar_tables() {
        assert_eq!(options().pick(&[]), None);
        assert_eq!(options().pick(&[100]), None);
        assert_eq!(options().pick(&[100, 100]), None);
        assert_eq!(options().pick(&[1000, 400, 100]), None);
        assert_eq!(options().pick(&[900, 100, 900, 100, 900, 100]), None);
    }

    #[test]
    fn picks_the_cheapest_run_of_similar_neighbours() {
        assert_eq!(options().pick(&[100, 150, 120]), Some(0..3));
        assert_eq!(options().pick(&[1000, 100, 150, 120]), Some(1..4));
        // Two eligible runs: the one with fewer bytes.
        assert_eq!(options().pick(&[900, 900, 900, 100, 100, 100]), Some(3..6));
        // Similarity is over the whole run, not between neighbours only.
        assert_eq!(options().pick(&[100, 190, 360]), None);
        // Tiny tables are treated as `small_table_bytes`.
        assert_eq!(options().pick(&[1, 9, 20]), Some(0..3));
        // Ties go to the oldest run.
        assert_eq!(options().pick(&[50, 50, 50, 5000, 50, 50, 50]), Some(0..3));
    }

    #[test]
    fn never_picks_more_than_the_limit() {
        assert_eq!(options().pick(&[100; 20]).map(|r| r.len()), Some(3));
        let all_or_nothing = CompactionOptions {
            min_tables: 5,
            ..options()
        };
        assert_eq!(all_or_nothing.pick(&[100; 20]), Some(0..5));
    }

    #[test]
    fn forces_progress_when_there_are_too_many_tables() {
        // No three neighbours are similar, and there are 7 > 6 tables. Two
        // windows tie at 1100 bytes; the older wins.
        let sizes = [900, 100, 900, 100, 900, 100, 400];
        assert_eq!(options().pick(&sizes), Some(1..4));
        assert_eq!(options().pick(&sizes[1..]), None, "within the limit");
    }

    #[test]
    fn repeated_picking_terminates_and_bounds_the_table_count() {
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut sizes: Vec<u64> = Vec::new();
        for _ in 0..3000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            sizes.push(state % 5000);
            while let Some(run) = options().pick(&sizes) {
                assert!(run.len() >= 2 && run.end <= sizes.len());
                let merged: u64 = sizes[run.clone()].iter().sum();
                sizes.splice(run, [merged]);
            }
            assert!(sizes.len() <= options().max_tables, "{sizes:?}");
        }
    }

    #[test]
    fn invalid_options_are_rejected() {
        type Change = fn(&mut CompactionOptions);
        let cases: [Change; 6] = [
            |o| o.min_tables = 1,
            |o| o.max_tables_per_compaction = 2,
            |o| o.max_tables = 2,
            |o| o.size_ratio = 0.5,
            |o| o.size_ratio = f64::NAN,
            |o| o.size_ratio = f64::INFINITY,
        ];
        for change in cases {
            let mut bad = options();
            change(&mut bad);
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        assert!(CompactionOptions::default().validate().is_ok());
    }
}
