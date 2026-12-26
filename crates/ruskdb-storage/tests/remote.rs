//! Conformance and latency checks against a real bucket.
//!
//! Skipped unless `RUSKDB_TEST_STORAGE` is set, for example
//! `r2://<account-id>/<bucket>/conformance`, with credentials in `AWS_*`.
//! Run with `--nocapture` to see the latency figures.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ruskdb_storage::{Storage, StorageOptions};

fn remote() -> Option<Storage> {
    let uri = std::env::var("RUSKDB_TEST_STORAGE").ok()?;
    let run = format!("{}/run-{}", uri.trim_end_matches('/'), std::process::id());
    Some(Storage::from_uri(&run, StorageOptions::default()).expect("open remote storage"))
}

fn percentiles(mut samples: Vec<Duration>) -> String {
    samples.sort();
    let at = |p: f64| samples[((samples.len() as f64 * p).ceil() as usize).clamp(1, samples.len()) - 1];
    format!(
        "p50 {:.0} ms, p90 {:.0} ms, max {:.0} ms (n={})",
        at(0.5).as_secs_f64() * 1e3,
        at(0.9).as_secs_f64() * 1e3,
        at(1.0).as_secs_f64() * 1e3,
        samples.len()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn bucket_meets_the_engine_contract() {
    let Some(s) = remote() else {
        eprintln!("RUSKDB_TEST_STORAGE not set; skipping");
        return;
    };

    // Put-if-absent: the primitive every commit rests on.
    assert!(s.put_if_absent("m/001", Bytes::from_static(b"first")).await.unwrap());
    assert!(!s.put_if_absent("m/001", Bytes::from_static(b"second")).await.unwrap());
    assert_eq!(s.get("m/001").await.unwrap().unwrap(), "first");

    // Sixteen writers race for one key: exactly one may win.
    let racers = (0..16).map(|i| {
        let s = s.clone();
        async move { s.put_if_absent("m/002", Bytes::from(format!("writer-{i}"))).await.unwrap() }
    });
    let wins = futures::future::join_all(racers).await.into_iter().filter(|won| *won).count();
    assert_eq!(wins, 1, "put-if-absent must admit exactly one writer");

    // Read-after-write, listing in key order, and listing after a key.
    assert!(s.get("m/999").await.unwrap().is_none());
    s.put("m/003", Bytes::from_static(b"x")).await.unwrap();
    let keys = |objects: Vec<ruskdb_storage::ObjectInfo>| -> Vec<String> {
        objects.into_iter().map(|o| o.path.rsplit('/').next().unwrap().to_owned()).collect()
    };
    assert_eq!(keys(s.list("m", None).await.unwrap()), ["001", "002", "003"]);
    assert_eq!(keys(s.list("m", Some("m/001")).await.unwrap()), ["002", "003"]);

    // A multipart upload from a file, ranged reads, and a streamed download.
    let dir = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..40usize << 20).map(|i| (i % 251) as u8).collect();
    let source = dir.path().join("source");
    std::fs::write(&source, &data).unwrap();
    assert_eq!(s.put_file("big", &source).await.unwrap().size, data.len() as u64);
    let key: Arc<str> = "big".into();
    for range in [0..10u64, (20 << 20) - 5..(20 << 20) + 5, data.len() as u64 - 7..data.len() as u64] {
        let got = s.read_cached(&key, data.len() as u64, range.clone()).await.unwrap();
        assert_eq!(&got[..], &data[range.start as usize..range.end as usize]);
    }
    let target = dir.path().join("target");
    assert_eq!(s.download("big", &target).await.unwrap(), Some(data.len() as u64));
    assert!(std::fs::read(&target).unwrap() == data);

    // Latency from here, for small and block-sized ranges and small writes.
    let mut small = Vec::new();
    let mut block = Vec::new();
    for i in 0..30u64 {
        let started = Instant::now();
        s.get_range("big", i * 1000..i * 1000 + 4096).await.unwrap();
        small.push(started.elapsed());
        let started = Instant::now();
        s.get_range("big", (i % 30) << 20..((i % 30) + 1) << 20).await.unwrap();
        block.push(started.elapsed());
    }
    let mut puts = Vec::new();
    let mut misses = Vec::new();
    for i in 0..15 {
        let started = Instant::now();
        s.put_if_absent(&format!("lat/{i:03}"), Bytes::from(vec![0u8; 2048])).await.unwrap();
        puts.push(started.elapsed());
        let started = Instant::now();
        assert!(s.get(&format!("lat/missing-{i}")).await.unwrap().is_none());
        misses.push(started.elapsed());
    }
    let started = Instant::now();
    futures::future::join_all((0..32u64).map(|i| s.get_range("big", i << 20..(i << 20) + 4096))).await;
    let burst = started.elapsed();
    println!("GET 4 KiB range:        {}", percentiles(small));
    println!("GET 1 MiB range:        {}", percentiles(block));
    println!("GET missing key:        {}", percentiles(misses));
    println!("PUT 2 KiB if-absent:    {}", percentiles(puts));
    println!("32 concurrent 4 KiB GETs: {:.0} ms in total", burst.as_secs_f64() * 1e3);

    // Clean up everything this run wrote.
    for object in s.list("", None).await.unwrap() {
        s.delete(&object.path).await.unwrap();
    }
    assert!(s.list("", None).await.unwrap().is_empty());
}
