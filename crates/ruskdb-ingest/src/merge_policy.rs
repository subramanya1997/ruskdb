//! Decides which splits to merge. Pure, so it can be tested exhaustively.

use ruskdb_metastore::SplitMeta;

#[derive(Debug, Clone)]
pub struct MergePolicy {
    /// Splits at or above this size are mature and never merged again, which
    /// bounds how many times any document is rewritten.
    pub target_docs: u64,
    /// Merge when this many splits share a size level.
    pub merge_factor: usize,
    /// Upper bound on splits in one merge.
    pub max_merge_factor: usize,
    /// Everything smaller than this counts as level 0.
    pub min_level_docs: u64,
    /// Segments inside a merged split grow to about this size and no
    /// further. A split is searched one core per segment, so one huge
    /// segment would leave most cores idle; segments this size also keep
    /// narrow time ranges, which range filters and time sorts use to skip.
    pub segment_target_docs: u64,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            target_docs: 10_000_000,
            merge_factor: 10,
            max_merge_factor: 12,
            min_level_docs: 100_000,
            segment_target_docs: 1_000_000,
        }
    }
}

impl MergePolicy {
    /// Size level: 0 below `min_level_docs`, then one level per factor of
    /// `merge_factor`. Merging a full level produces a split one level up, so
    /// each document is rewritten O(log n) times.
    fn level(&self, num_docs: u64) -> u32 {
        let mut level = 0;
        let mut bound = self.min_level_docs;
        while num_docs >= bound {
            level += 1;
            match bound.checked_mul(self.merge_factor.max(2) as u64) {
                Some(next) => bound = next,
                None => break,
            }
        }
        level
    }

    /// Groups of splits to merge now. A split appears in at most one group.
    pub fn plan(&self, splits: &[SplitMeta]) -> Vec<Vec<SplitMeta>> {
        let mut by_level: std::collections::BTreeMap<u32, Vec<&SplitMeta>> = Default::default();
        for split in splits.iter().filter(|s| s.num_docs < self.target_docs) {
            by_level.entry(self.level(split.num_docs)).or_default().push(split);
        }
        let mut plans = Vec::new();
        for (_, mut level) in by_level {
            // Oldest first: ids are ULIDs, so id order is creation order, and
            // merging neighbours keeps each split's time range tight.
            level.sort_by(|a, b| a.id.cmp(&b.id));
            let mut group: Vec<SplitMeta> = Vec::new();
            let mut docs = 0u64;
            for split in level {
                group.push(split.clone());
                docs += split.num_docs;
                if group.len() == self.max_merge_factor || docs >= self.target_docs {
                    plans.push(std::mem::take(&mut group));
                    docs = 0;
                }
            }
            if group.len() >= self.merge_factor {
                plans.push(group);
            }
        }
        plans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(id: usize, num_docs: u64) -> SplitMeta {
        SplitMeta {
            id: format!("{id:05}"),
            num_docs,
            size_bytes: num_docs * 100,
            footer_offset: 0,
            time_range: None,
            multi_valued_fields: None,
            created_at_ms: 0,
        }
    }

    fn splits(sizes: &[u64]) -> Vec<SplitMeta> {
        sizes.iter().enumerate().map(|(i, &n)| split(i, n)).collect()
    }

    #[test]
    fn levels_step_by_merge_factor() {
        let policy = MergePolicy::default();
        assert_eq!(policy.level(0), 0);
        assert_eq!(policy.level(99_999), 0);
        assert_eq!(policy.level(100_000), 1);
        assert_eq!(policy.level(999_999), 1);
        assert_eq!(policy.level(1_000_000), 2);
        assert!(policy.level(u64::MAX) < 64, "must terminate without overflow");
    }

    #[test]
    fn too_few_splits_are_left_alone() {
        let policy = MergePolicy::default();
        assert!(policy.plan(&[]).is_empty());
        assert!(policy.plan(&splits(&[1000; 9])).is_empty());
    }

    #[test]
    fn a_full_level_is_merged() {
        let policy = MergePolicy::default();
        let plans = policy.plan(&splits(&[1000; 10]));
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].len(), 10);
    }

    #[test]
    fn groups_are_capped_and_remainders_wait() {
        let policy = MergePolicy::default();
        let plans = policy.plan(&splits(&[1000; 25]));
        assert_eq!(plans.iter().map(Vec::len).collect::<Vec<_>>(), [12, 12]);
        let plans = policy.plan(&splits(&[1000; 34]));
        assert_eq!(plans.iter().map(Vec::len).collect::<Vec<_>>(), [12, 12, 10]);
    }

    #[test]
    fn levels_do_not_mix() {
        let policy = MergePolicy::default();
        // Nine small and nine medium: neither level is full.
        let mut sizes = vec![1000u64; 9];
        sizes.extend([200_000u64; 9]);
        assert!(policy.plan(&splits(&sizes)).is_empty());
        // Filling the small level merges only the small ones.
        sizes.push(1000);
        let plans = policy.plan(&splits(&sizes));
        assert_eq!(plans.len(), 1);
        assert!(plans[0].iter().all(|s| s.num_docs == 1000));
    }

    #[test]
    fn mature_splits_are_never_merged() {
        let policy = MergePolicy::default();
        assert!(policy.plan(&splits(&[10_000_000; 30])).is_empty());
        assert!(policy.plan(&splits(&[25_000_000; 30])).is_empty());
    }

    #[test]
    fn a_group_closes_once_it_reaches_the_target() {
        let policy = MergePolicy::default();
        // Each is 4M docs: three reach the 10M target, so groups are 3, 3, 3
        // and the tenth waits.
        let plans = policy.plan(&splits(&[4_000_000; 10]));
        assert_eq!(plans.iter().map(Vec::len).collect::<Vec<_>>(), [3, 3, 3]);
    }

    #[test]
    fn each_split_is_planned_at_most_once_and_oldest_first() {
        let policy = MergePolicy { merge_factor: 3, max_merge_factor: 4, ..MergePolicy::default() };
        let mut input = splits(&[500; 11]);
        input.reverse(); // manifest order should not matter
        let plans = policy.plan(&input);
        let ids: Vec<&str> = plans.iter().flatten().map(|s| s.id.as_str()).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(ids.len(), unique.len());
        assert_eq!(
            plans[0].iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["00000", "00001", "00002", "00003"]
        );
    }

    #[test]
    fn repeated_merging_converges() {
        // Simulate: every plan becomes one split holding the sum of its inputs.
        let policy = MergePolicy::default();
        let mut live = splits(&[10_000; 1000]);
        let mut next_id = live.len();
        let mut rounds = 0;
        loop {
            let plans = policy.plan(&live);
            if plans.is_empty() {
                break;
            }
            for plan in plans {
                live.retain(|s| !plan.iter().any(|p| p.id == s.id));
                live.push(split(next_id, plan.iter().map(|s| s.num_docs).sum()));
                next_id += 1;
            }
            rounds += 1;
            assert!(rounds < 20, "merge policy did not converge");
        }
        assert_eq!(live.iter().map(|s| s.num_docs).sum::<u64>(), 10_000_000);
        assert!(live.len() < 30, "{} splits left", live.len());
    }
}
