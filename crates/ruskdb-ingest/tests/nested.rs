//! Nested objects stay with the documents they are in, whatever happens to
//! these.

use std::collections::BTreeMap;

use ruskdb_common::{IndexConfig, Mapping};
use ruskdb_ingest::{Action, DocInput, MergeOptions, Update, merge_splits};
use ruskdb_metastore::{deletes_key, split_key};
use ruskdb_split::{DeletedDocs, DocMapper, SplitDirectory, SplitLevel};
use ruskdb_testkit::{TestCluster, index_config};
use serde_json::{Value, json};
use tantivy::schema::Value as _;
use tantivy::{Index, ReloadPolicy, Searcher, TantivyDocument};

fn config(mapping: Value) -> IndexConfig {
    IndexConfig { mapping: Mapping::from_request(&mapping).unwrap(), ..index_config("orders", &[], None) }
}

fn orders() -> IndexConfig {
    config(json!({ "properties": {
        "note": { "type": "keyword" },
        "items": { "type": "nested", "properties": {
            "n": { "type": "long" },
            "sku": { "type": "keyword" },
            "parts": { "type": "nested", "properties": { "m": { "type": "long" }, "t": { "type": "text" } } },
        } },
        "payments": { "type": "nested", "include_in_parent": true, "properties": { "sum": { "type": "long" } } },
    } }))
}

/// Of a document: the numbers of its items with those of their parts, and of
/// its payments, as nested objects and by themselves.
type Found = (Vec<(i64, Vec<i64>)>, Vec<i64>, Vec<i64>);

fn searcher(index: &Index) -> Searcher {
    index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().map(|r| r.searcher()).unwrap()
}

fn numbers(searcher: &Searcher, ordinal: usize, field: &str, doc: u32) -> Vec<i64> {
    let column = searcher.segment_reader(ordinal as u32).fast_fields().i64(field).unwrap();
    column.values_for_doc(doc).collect()
}

/// What a split has, by the ids of the documents that are left.
fn read(directory: SplitDirectory, mapper: &DocMapper, deleted: &DeletedDocs) -> BTreeMap<String, Found> {
    let index = Index::open(directory.clone()).unwrap();
    let documents = searcher(&index);
    let levels: BTreeMap<String, SplitLevel> =
        directory.levels().unwrap().into_iter().map(|level| (level.path.to_string(), level)).collect();
    let open = |path: &str| {
        let level = levels.get(path)?;
        Some((level, searcher(&level.open(&mapper.level(path)?.mapper).unwrap())))
    };
    let (items, parts, payments) = (open("items"), open("items.parts"), open("payments"));
    // The objects of `parent`, as the ordinal of a segment and numbers in it.
    let objects = |level: &Option<(&SplitLevel, Searcher)>, around: &str, parent: u32| {
        let Some((level, searcher)) = level else { return (0, 0..0, String::new()) };
        let Some(id) = level.segment_in(around) else { return (0, 0..0, String::new()) };
        let ordinal = searcher.segment_readers().iter().position(|s| s.segment_id().uuid_string() == id);
        let ordinal = ordinal.unwrap();
        let links = level.links(id).unwrap();
        assert_eq!(links.num_objects(), searcher.segment_reader(ordinal as u32).max_doc());
        let range = links.objects(parent);
        assert!(range.clone().all(|object| links.parent(object) == parent));
        (ordinal, range, id.to_string())
    };
    let mut found = BTreeMap::new();
    for (ordinal, segment) in documents.segment_readers().iter().enumerate() {
        let around = segment.segment_id().uuid_string();
        for doc in (0..segment.max_doc()).filter(|doc| !deleted.contains(&around, *doc)) {
            let stored: TantivyDocument =
                documents.doc(tantivy::DocAddress::new(ordinal as u32, doc)).unwrap();
            let id = stored.get_first(mapper.id_field()).unwrap().as_str().unwrap().to_string();
            let (at, range, inner) = objects(&items, &around, doc);
            let of_item = |item: u32| {
                let n = numbers(&items.as_ref().unwrap().1, at, "items.n", item)[0];
                let (at, range, _) = objects(&parts, &inner, item);
                let part = |part| numbers(&parts.as_ref().unwrap().1, at, "items.parts.m", part)[0];
                (n, range.map(part).collect())
            };
            let (at_payment, sums, _) = objects(&payments, &around, doc);
            let sum = |object| numbers(&payments.as_ref().unwrap().1, at_payment, "payments.sum", object)[0];
            let own = numbers(&documents, ordinal, "payments.sum", doc);
            let before = found.insert(id, (range.map(of_item).collect(), sums.map(sum).collect(), own));
            assert!(before.is_none());
        }
    }
    found
}

async fn all(cluster: &TestCluster) -> BTreeMap<String, Found> {
    let manifest = cluster.metastore.refresh("orders").await.unwrap();
    let mut found = BTreeMap::new();
    for split in &manifest.splits {
        let key = split_key("orders", &split.id);
        let directory =
            SplitDirectory::open(cluster.storage.clone(), &key, split.size_bytes, split.footer_offset)
                .await
                .unwrap();
        let mut deleted = DeletedDocs::default();
        if let Some(meta) = &split.deletes {
            let list = cluster.storage.get(&deletes_key("orders", &meta.id)).await.unwrap().unwrap();
            deleted = DeletedDocs::read(&list, meta.count).unwrap();
        }
        let config = manifest.config.clone();
        let read = move || read(directory, &DocMapper::new(&config).unwrap(), &deleted);
        let of_split = tokio::task::spawn_blocking(read).await.unwrap();
        for (id, doc) in of_split {
            assert!(found.insert(id, doc).is_none());
        }
    }
    found
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % limit
    }

    fn numbers(&mut self, most: u64) -> Vec<i64> {
        (0..self.below(most + 1)).map(|_| self.below(1000) as i64).collect()
    }
}

fn document(found: &Found) -> Value {
    let part = |m: &i64| json!({ "m": m, "t": format!("part {m} of many") });
    let item = |(n, parts): &(i64, Vec<i64>)| match &parts[..] {
        [] => json!({ "n": n, "sku": format!("s{n}") }),
        [one] => json!({ "n": n, "parts": part(one) }),
        many => json!({ "n": n, "parts": many.iter().map(part).collect::<Vec<_>>() }),
    };
    let mut doc = json!({ "note": "x", "items": found.0.iter().map(item).collect::<Vec<_>>() });
    if !found.1.is_empty() {
        doc["payments"] = found.1.iter().map(|sum| json!({ "sum": sum })).collect();
    }
    doc
}

#[tokio::test(flavor = "multi_thread")]
async fn objects_stay_with_their_documents_through_updates_and_merges() {
    for (seed, threads) in [(1, 1), (2, 3), (3, 1), (4, 2)] {
        let mut random = Random(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed));
        let cluster = TestCluster::with(Default::default(), |config| {
            config.writer_threads = threads;
            config.writer_memory_bytes = 64 << 20;
            config.single_segment_splits = seed % 2 == 0;
        });
        cluster.create_index(orders()).await;
        let mut expected: BTreeMap<String, Found> = BTreeMap::new();
        for round in 0..12 {
            let mut inputs = Vec::new();
            for _ in 0..random.below(40) + 1 {
                let id = random.below(60).to_string();
                let input = |action, raw: Value| DocInput {
                    id: Some(id.clone()),
                    raw: raw.to_string(),
                    action,
                    ..Default::default()
                };
                match random.below(6) {
                    0 => {
                        expected.remove(&id);
                        inputs.push(input(Action::Delete, json!({})));
                    }
                    // Only the payments change, and the items stay.
                    1 if expected.contains_key(&id) => {
                        let sums = random.numbers(3);
                        let new = json!({ "payments": sums.iter().map(|n| json!({ "sum": n })).collect::<Vec<_>>() });
                        let doc = expected.get_mut(&id).unwrap();
                        (doc.1, doc.2) = (sums.clone(), sums);
                        inputs.push(input(Action::Update(Update::default()), new));
                    }
                    _ => {
                        // Rounds without any objects make splits without them.
                        let most = if round % 4 == 3 { 0 } else { 4 };
                        let items = random.numbers(most).into_iter();
                        let items = items.map(|n| (n, random.numbers(3))).collect();
                        let sums = random.numbers(most);
                        let doc = (items, sums.clone(), sums);
                        inputs.push(input(Action::Index, document(&doc)));
                        expected.insert(id, doc);
                    }
                }
            }
            for result in cluster.ingest.write("orders", inputs).await.unwrap() {
                assert!(result.error.is_none(), "{:?}", result.error);
            }
            assert_eq!(all(&cluster).await, expected, "seed {seed} round {round}");
            if round % 3 == 2 {
                let splits = cluster.metastore.refresh("orders").await.unwrap().splits.clone();
                let options = MergeOptions::new(1 + random.below(120));
                let dir = cluster.scratch_dir();
                merge_splits(&cluster.storage, &cluster.metastore, "orders", &splits, dir, options)
                    .await
                    .unwrap();
                assert_eq!(cluster.num_splits("orders").await, 1);
                assert_eq!(all(&cluster).await, expected, "seed {seed} round {round}, merged");
            }
        }
    }
}
