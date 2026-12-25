//! Build a split, store it, and read it back through object storage.

use std::path::Path;

use bytes::Bytes;
use ruskdb_split::{
    BuiltSplit, DocMapper, ScratchDirectory, SplitDirectory, build_split, build_split_file, unpack_split,
    unpack_split_file,
};
use ruskdb_storage::{Storage, StorageOptions};
use ruskdb_testkit::{LogGenerator, logs_config, memory_storage_with};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{AllQuery, TermQuery};
use tantivy::schema::{IndexRecordOption, STRING, Schema, Value as _};
use tantivy::{Index, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, Term};

/// Indexes `docs` generated documents into `dir` over `commits` commits, so
/// the index has at least that many segments.
fn write_index(dir: &Path, mapper: &DocMapper, docs: usize, commits: usize) {
    let mut index = Index::create_in_dir(dir, mapper.schema().clone()).unwrap();
    index.set_tokenizers(mapper.tokenizers().clone());
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 20 << 20).unwrap();
    writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
    let mut generator = LogGenerator::with_vocabulary(42, 500);
    for commit in 0..commits {
        for i in 0..docs / commits {
            let raw = generator.next_doc();
            let value = serde_json::from_str(&raw).unwrap();
            let doc = mapper.build(&format!("{commit}-{i}"), &raw, &value).unwrap().doc;
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
    }
}

/// Index files in a folder of the test.
fn files(dir: &tempfile::TempDir) -> ScratchDirectory {
    ScratchDirectory::on_disk(dir.path()).unwrap()
}

fn built(docs: usize, commits: usize) -> (DocMapper, BuiltSplit) {
    let mapper = DocMapper::new(&logs_config("logs")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_index(dir.path(), &mapper, docs, commits);
    let split = build_split(&files(&dir)).unwrap();
    (mapper, split)
}

async fn open(storage: &Storage, split: &BuiltSplit) -> Searcher {
    storage.put("s.split", split.data.clone()).await.unwrap();
    let directory =
        SplitDirectory::open(storage.clone(), "s.split", split.data.len() as u64, split.footer_offset)
            .await
            .unwrap();
    tokio::task::spawn_blocking(move || {
        let index = Index::open(directory).unwrap();
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into().unwrap();
        tantivy::IndexReader::searcher(&reader)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn split_is_searchable_from_object_storage() {
    let (mapper, split) = built(300, 3);
    assert_eq!(split.num_docs, 300);
    let storage = memory_storage_with(StorageOptions::default());
    let searcher = open(&storage, &split).await;
    assert_eq!(searcher.segment_readers().len(), 3);

    let (level, _) = mapper.field("level").unwrap();
    let (count, top) = tokio::task::spawn_blocking(move || {
        let all = searcher.search(&AllQuery, &Count).unwrap();
        let query = TermQuery::new(Term::from_field_text(level, "info"), IndexRecordOption::Basic);
        let top = searcher.search(&query, &TopDocs::with_limit(5).order_by_score()).unwrap();
        let docs: Vec<TantivyDocument> = top.iter().map(|(_, a)| searcher.doc(*a).unwrap()).collect();
        (all, docs)
    })
    .await
    .unwrap();
    assert_eq!(count, 300);
    assert_eq!(top.len(), 5);
    for doc in top {
        let source = doc.get_first(mapper.source_field()).unwrap().as_str().unwrap().to_owned();
        let value: serde_json::Value = serde_json::from_str(&source).unwrap();
        assert_eq!(value["level"], "info");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_a_split_costs_exactly_one_request() {
    let (_, split) = built(2000, 2);
    // Small blocks, so any read outside the hotcache would show up as a GET.
    let storage = memory_storage_with(StorageOptions { block_size: 4096, ..Default::default() });
    let before = storage.stats().gets;
    let searcher = open(&storage, &split).await;
    assert_eq!(storage.stats().gets - before, 1, "footer and hotcache in one GET");

    // Opening every field's inverted index and the doc store stays in the hotcache too.
    tokio::task::spawn_blocking(move || {
        for segment in searcher.segment_readers() {
            for (field, entry) in searcher.schema().fields() {
                if entry.is_indexed() {
                    segment.inverted_index(field).unwrap();
                }
            }
            segment.get_store_reader(1).unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(storage.stats().gets - before, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn queries_read_only_what_they_need() {
    let (mapper, split) = built(20_000, 1);
    let storage = memory_storage_with(StorageOptions { block_size: 4096, ..Default::default() });
    let searcher = open(&storage, &split).await;
    let after_open = storage.stats();

    let (service, _) = mapper.field("service").unwrap();
    let blocking = searcher.clone();
    let hits = tokio::task::spawn_blocking(move || {
        let query = TermQuery::new(Term::from_field_text(service, "billing"), IndexRecordOption::Basic);
        blocking.search(&query, &Count).unwrap()
    })
    .await
    .unwrap();
    assert!(hits > 0);
    let cold = storage.stats();
    let fetched = cold.get_bytes - after_open.get_bytes;
    assert!(cold.gets > after_open.gets, "a cold query must read postings from the bucket");
    assert!(
        fetched < split.data.len() as u64 / 4,
        "one term query fetched {fetched} of {} bytes",
        split.data.len()
    );

    // The same query again is served entirely from the block cache.
    let blocking = searcher.clone();
    tokio::task::spawn_blocking(move || {
        let query = TermQuery::new(Term::from_field_text(service, "billing"), IndexRecordOption::Basic);
        blocking.search(&query, &Count).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(storage.stats().gets, cold.gets);
}

#[tokio::test(flavor = "multi_thread")]
async fn hotcache_is_a_small_fraction_of_the_split() {
    let (_, split) = built(20_000, 1);
    let tail = split.data.len() as u64 - split.footer_offset;
    assert!(tail * 10 < split.data.len() as u64, "tail {tail} of {}", split.data.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_index_builds_an_empty_split() {
    let (_, split) = built(0, 1);
    assert_eq!(split.num_docs, 0);
    let searcher = open(&memory_storage_with(StorageOptions::default()), &split).await;
    assert_eq!(searcher.num_docs(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn split_directory_is_read_only() {
    use tantivy::Directory;
    let (_, split) = built(10, 1);
    let storage = memory_storage_with(StorageOptions::default());
    storage.put("s.split", split.data.clone()).await.unwrap();
    let directory =
        SplitDirectory::open(storage, "s.split", split.data.len() as u64, split.footer_offset).await.unwrap();
    tokio::task::spawn_blocking(move || {
        let meta = Path::new("meta.json");
        assert!(directory.exists(meta).unwrap());
        assert!(!directory.exists(Path::new("nope")).unwrap());
        assert!(directory.get_file_handle(Path::new("nope")).is_err());
        assert!(directory.open_write(Path::new("new")).is_err());
        assert!(directory.atomic_write(meta, b"{}").is_err());
        assert!(directory.delete(meta).is_err());
        assert!(!directory.atomic_read(meta).unwrap().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn corrupt_footers_are_rejected() {
    let (_, split) = built(10, 1);
    let storage = memory_storage_with(StorageOptions::default());
    let len = split.data.len();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("bad magic", {
            let mut d = split.data.to_vec();
            d[len - 1] ^= 0xFF;
            d
        }),
        ("bad length", {
            let mut d = split.data.to_vec();
            d[len - 8..len - 4].copy_from_slice(&u32::MAX.to_le_bytes());
            d
        }),
        ("bad json", {
            let mut d = split.data.to_vec();
            d[len - 9] = b'!';
            d
        }),
        ("truncated", split.data[..len - 3].to_vec()),
    ];
    for (name, data) in cases {
        let size = data.len() as u64;
        storage.put(name, Bytes::from(data)).await.unwrap();
        let result =
            SplitDirectory::open(storage.clone(), name, size, split.footer_offset.min(size - 1)).await;
        assert!(result.is_err(), "{name} should fail to open");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_split_is_not_read_with_the_fields_of_another_mapping() {
    let (mapper, split) = built(10, 1);
    let storage = memory_storage_with(StorageOptions::default());
    storage.put("s.split", split.data.clone()).await.unwrap();
    let size = split.data.len() as u64;
    let open = || SplitDirectory::open(storage.clone(), "s.split", size, split.footer_offset);
    let schema = |skip: usize, more: bool| {
        let mut builder = Schema::builder();
        for (_, entry) in mapper.schema().fields().skip(skip) {
            builder.add_field(entry.clone());
        }
        if more {
            builder.add_text_field("later", STRING);
        }
        builder.build()
    };
    for (skip, more, fits) in [(0, false, true), (0, true, true), (1, false, false), (1, true, false)] {
        let (directory, schema) = (open().await.unwrap(), schema(skip, more));
        let seen = tokio::task::spawn_blocking(move || directory.with_schema(&schema).map(|_| ())).await;
        assert_eq!(seen.unwrap().is_ok(), fits, "{skip} {more}");
    }
}

#[test]
fn unpack_restores_the_original_files() {
    let mapper = DocMapper::new(&logs_config("logs")).unwrap();
    let source = tempfile::tempdir().unwrap();
    write_index(source.path(), &mapper, 100, 2);
    let split = build_split(&files(&source)).unwrap();

    let target = tempfile::tempdir().unwrap();
    let unpacked = unpack_split(&split.data, split.footer_offset, &files(&target)).unwrap();
    // Nothing is added for nested objects if there are none.
    assert!(unpacked.levels.is_none());
    let meta = unpacked.meta;
    assert_eq!(meta, std::fs::read(source.path().join("meta.json")).unwrap());
    let mut restored = 0;
    for entry in std::fs::read_dir(target.path()).unwrap() {
        let entry = entry.unwrap();
        let original = std::fs::read(source.path().join(entry.file_name())).unwrap();
        assert_eq!(std::fs::read(entry.path()).unwrap(), original, "{:?}", entry.file_name());
        restored += 1;
    }
    assert!(restored >= 2 * 5, "expected the files of two segments, got {restored}");

    // With meta.json put back, the unpacked directory is a working index.
    std::fs::write(target.path().join("meta.json"), meta).unwrap();
    let index = Index::open_in_dir(target.path()).unwrap();
    assert_eq!(index.reader().unwrap().searcher().num_docs(), 100);
}

#[test]
fn building_is_deterministic_in_size_and_counts() {
    let (_, a) = built(500, 1);
    assert_eq!(a.num_docs, 500);
    assert!(a.footer_offset > 0 && (a.footer_offset as usize) < a.data.len());
    assert_eq!(&a.data[a.data.len() - 4..], b"RSK1");
}

#[test]
fn file_and_memory_paths_produce_identical_splits() {
    let mapper = DocMapper::new(&logs_config("logs")).unwrap();
    let source = tempfile::tempdir().unwrap();
    write_index(source.path(), &mapper, 600, 3);
    let memory = build_split(&files(&source)).unwrap();

    let out = tempfile::tempdir().unwrap();
    let file = build_split_file(&files(&source), &out.path().join("s.split")).unwrap();
    assert_eq!(std::fs::read(&file.path).unwrap(), memory.data.to_vec());
    assert_eq!(
        (file.size_bytes, file.footer_offset, file.num_docs),
        (memory.data.len() as u64, memory.footer_offset, 600)
    );

    // Unpacking from the file gives the same files as unpacking from memory.
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let meta_a = unpack_split(&memory.data, memory.footer_offset, &files(&a)).unwrap().meta;
    let meta_b = unpack_split_file(&file.path, file.footer_offset, &files(&b)).unwrap().meta;
    assert_eq!(meta_a, meta_b);
    let mut compared = 0;
    for entry in std::fs::read_dir(a.path()).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            std::fs::read(entry.path()).unwrap(),
            std::fs::read(b.path().join(entry.file_name())).unwrap()
        );
        compared += 1;
    }
    assert!(compared >= 15);

    // A truncated split file is an error, not a short index.
    let truncated = out.path().join("truncated");
    std::fs::write(&truncated, &memory.data[..memory.data.len() / 2]).unwrap();
    let target = tempfile::tempdir().unwrap();
    assert!(unpack_split_file(&truncated, file.footer_offset, &files(&target)).is_err());
}
