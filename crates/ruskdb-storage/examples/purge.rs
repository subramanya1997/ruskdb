//! Deletes every object under a storage URI. For cleaning up test prefixes.
//!
//! `cargo run -p ruskdb-storage --example purge -- r2://<account>/<bucket>/<prefix>`

use ruskdb_storage::{Storage, StorageOptions};

#[tokio::main]
async fn main() {
    let uri = std::env::args().nth(1).expect("usage: purge <storage-uri>");
    let storage = Storage::from_uri(&uri, StorageOptions::default()).expect("open storage");
    let objects = storage.list("", None).await.expect("list");
    let bytes: u64 = objects.iter().map(|o| o.size).sum();
    for object in &objects {
        storage.delete(&object.path).await.expect("delete");
    }
    println!("deleted {} objects, {:.1} MiB", objects.len(), bytes as f64 / 1048576.0);
}
