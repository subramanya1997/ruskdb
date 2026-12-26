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
        let planned: Vec<String> = plans.iter().flatten().map(|s| s.id.clone()).collect();
        plans.extend(self.plan_rewrites(splits).into_iter().filter(|plan| !planned.contains(&plan[0].id)));
        plans
    }

    /// Splits, of any size, most of whose documents have been deleted: they
    /// are read and stored for the sake of a minority, so each is rewritten
    /// without the rest. That happens at most once per halving, so the work
    /// stays in proportion to what is written.
    fn plan_rewrites(&self, splits: &[SplitMeta]) -> Vec<Vec<SplitMeta>> {
        let mostly_deleted = |s: &&SplitMeta| s.deletes.as_ref().is_some_and(|d| d.count > s.num_docs);
        splits.iter().filter(mostly_deleted).map(|s| vec![s.clone()]).collect()
    }
}

impl MergePolicy {
    /// Merges for an index nothing is being written to. The tiers of
    /// [`plan`](Self::plan) leave up to `merge_factor` splits in each, which
    /// suits a stream of writes but makes every search of a small or
    /// settled index pay for each of them. Here the smallest splits are
    /// merged together, taking in the next one up while it is no more than
    /// twice what is already in hand, so a large split is not rewritten to
    /// absorb a few small ones and each document is still rewritten only
    /// O(log n) times.
    pub fn plan_quiet(&self, splits: &[SplitMeta]) -> Vec<Vec<SplitMeta>> {
        let mut small: Vec<&SplitMeta> = splits.iter().filter(|s| s.num_docs < self.target_docs).collect();
        small.sort_by(|a, b| a.num_docs.cmp(&b.num_docs).then(a.id.cmp(&b.id)));
        let mut group: Vec<SplitMeta> = Vec::new();
        let mut docs = 0u64;
        for split in small {
            let comparable = group.len() < 2 || split.num_docs <= docs.saturating_mul(2);
            if !comparable || docs + split.num_docs > self.target_docs || group.len() == MAX_SPLITS_PER_MERGE
            {
                break;
            }
            docs += split.num_docs;
            group.push(split.clone());
        }
        // Keep creation order inside the merged split.
        group.sort_by(|a, b| a.id.cmp(&b.id));
        if group.len() >= 2 { vec![group] } else { self.plan_rewrites(splits) }
    }

    /// Merges for an explicit request to compact: every split that is not
    /// mature, oldest first, into as few splits as `target_docs` allows.
    /// Splits with deleted documents are rewritten without them, whatever
    /// their size.
    pub fn plan_all(&self, splits: &[SplitMeta]) -> Vec<Vec<SplitMeta>> {
        let (mut open, mature): (Vec<&SplitMeta>, Vec<&SplitMeta>) =
            splits.iter().partition(|s| s.num_docs < self.target_docs);
        open.sort_by(|a, b| a.id.cmp(&b.id));
        let mut plans: Vec<Vec<SplitMeta>> = mature.into_iter().map(|s| vec![s.clone()]).collect();
        let mut group: Vec<SplitMeta> = Vec::new();
        let mut docs = 0u64;
        for split in open {
            if !group.is_empty()
                && (docs + split.num_docs > self.target_docs || group.len() == MAX_SPLITS_PER_MERGE)
            {
                plans.push(std::mem::take(&mut group));
                docs = 0;
            }
            docs += split.num_docs;
            group.push(split.clone());
        }
        plans.push(group);
        plans.retain(|group| group.len() >= 2 || group.iter().any(|s| s.deletes.is_some()));
        plans
    }
}

/// Splits read at once by one merge outside the tiers.
const MAX_SPLITS_PER_MERGE: usize = 32;

#[cfg(test)]
mod tests {
    use ruskdb_metastore::DeletesMeta;

    use super::*;

    #[test]
    fn quiet_merges_take_comparable_splits_and_leave_big_ones() {
        let policy = MergePolicy::default();
        let ids = |plans: Vec<Vec<SplitMeta>>| -> Vec<Vec<u64>> {
            plans.iter().map(|g| g.iter().map(|s| s.num_docs).collect()).collect()
        };
        // Ten of a kind, which the tiers would leave alone until the tenth.
        assert_eq!(ids(policy.plan_quiet(&splits(&[30_000; 6]))), [vec![30_000; 6]]);
        // A big split is not rewritten for the sake of three small ones.
        assert_eq!(
            ids(policy.plan_quiet(&splits(&[300_000, 1_000, 2_000, 1_500]))),
            [vec![1_000, 2_000, 1_500]]
        );
        // Once they are comparable, it is taken in.
        assert_eq!(ids(policy.plan_quiet(&splits(&[300_000, 200_000, 150_000]))).len(), 1);
        // One split, or only mature ones: nothing to do.
        assert!(policy.plan_quiet(&splits(&[5_000])).is_empty());
        assert!(policy.plan_quiet(&splits(&[policy.target_docs, policy.target_docs])).is_empty());
        // Repeating it settles.
        let mut sizes = vec![325_000, 40_000, 32_000, 32_000, 32_000, 7_000, 3_000];
        for _ in 0..10 {
            let Some(group) = policy.plan_quiet(&splits(&sizes)).pop() else { break };
            let merged: u64 = group.iter().map(|s| s.num_docs).sum();
            for split in &group {
                let at = sizes.iter().position(|n| *n == split.num_docs).unwrap();
                sizes.remove(at);
            }
            sizes.push(merged);
        }
        assert!(sizes.len() <= 2, "{sizes:?}");
    }

    #[test]
    fn an_explicit_compaction_merges_everything_that_is_not_mature() {
        let policy = MergePolicy { target_docs: 1_000, ..MergePolicy::default() };
        let plans = policy.plan_all(&splits(&[1_000, 300, 10, 600, 5_000, 200, 400]));
        let sizes: Vec<Vec<u64>> = plans.iter().map(|g| g.iter().map(|s| s.num_docs).collect()).collect();
        assert_eq!(sizes, [vec![300, 10, 600], vec![200, 400]]);
        assert!(policy.plan_all(&splits(&[10])).is_empty());
        // Deleted documents go whatever the size, one split at a time.
        let mut held = splits(&[1_000, 5_000, 10]);
        held[1].deletes = Some(DeletesMeta { id: "d".into(), count: 1 });
        assert_eq!(policy.plan_all(&held), [vec![held[1].clone()]]);
    }

    fn split(id: usize, num_docs: u64) -> SplitMeta {
        SplitMeta {
            id: format!("{id:05}"),
            num_docs,
            size_bytes: num_docs * 100,
            footer_offset: 0,
            time_range: None,
            multi_valued_fields: None,
            created_at_ms: 0,
            deletes: None,
            first_seq_no: 0,
            versions: None,
            vectors: Default::default(),
            crc32: None,
            suggested_bytes: Default::default(),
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
