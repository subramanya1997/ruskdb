//! Object storage access for R2, S3 and the local filesystem.
//!
//! Adds block-aligned cached range reads, request accounting, and optional
//! simulated latency (for benchmarking cold reads on a laptop) on top of
//! `object_store`.

mod folder;
mod pace;

use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::{StreamExt, TryStreamExt};
use object_store::aws::AmazonS3Builder;
use object_store::local::LocalFileSystem;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{
    GetOptions, GetRange, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, WriteMultipart,
};
use ruskdb_common::{Error, Result};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinHandle;

use folder::Folder;
pub use folder::Unfinished;
pub use pace::Pace;

/// Objects larger than this cannot be copied with one request.
const LARGEST_COPY: u64 = 5 << 30;

/// Objects larger than this are uploaded in parts.
const MULTIPART_THRESHOLD: usize = 32 << 20;
const MULTIPART_CHUNK: usize = 16 << 20;

#[derive(Debug, Clone)]
pub struct StorageOptions {
    /// Cache granularity. Reads are widened to multiples of this.
    pub block_size: u64,
    /// Memory budget for cached blocks.
    pub cache_bytes: u64,
    /// Median delay added to every GET, to imitate a remote bucket. PUTs get
    /// 1.6x this. Zero disables it.
    pub simulated_latency: Duration,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self { block_size: 1 << 20, cache_bytes: 1 << 30, simulated_latency: Duration::ZERO }
    }
}

#[derive(Debug, Default)]
struct Counters {
    gets: AtomicU64,
    get_bytes: AtomicU64,
    puts: AtomicU64,
    put_bytes: AtomicU64,
    lists: AtomicU64,
    deletes: AtomicU64,
    cache_hit_blocks: AtomicU64,
    cache_miss_blocks: AtomicU64,
}

/// Point-in-time copy of the request counters.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct StorageStats {
    pub gets: u64,
    pub get_bytes: u64,
    pub puts: u64,
    pub put_bytes: u64,
    pub lists: u64,
    pub deletes: u64,
    pub cache_hit_blocks: u64,
    pub cache_miss_blocks: u64,
}

/// Written to ask the store for the time. Nothing is in it.
const CLOCK: &str = "clock";

#[derive(Debug, Clone)]
pub struct ObjectInfo {
    /// Key relative to the storage root.
    pub path: String,
    pub size: u64,
    /// When it was written, by the clock of the store.
    pub modified_at_ms: u64,
    /// Another one whenever something else is written under the key. Not all
    /// stores have such.
    pub tag: Option<String>,
}

/// What an object consists of, to tell later whether it still does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contents {
    pub size: u64,
    pub crc32: u32,
}

impl Contents {
    pub fn of(data: &[u8]) -> Self {
        Self { size: data.len() as u64, crc32: crc32fast::hash(data) }
    }
}

/// Who runs a bucket. Credentials are always those in the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Service {
    /// The region and the endpoint are in the environment, too.
    S3,
    R2 {
        account: String,
    },
}

impl Service {
    fn open(&self, bucket: &str) -> Result<Arc<dyn ObjectStore>> {
        let builder = AmazonS3Builder::from_env().with_bucket_name(bucket);
        let builder = match self {
            Self::S3 => builder,
            Self::R2 { account } => builder
                .with_region("auto")
                .with_endpoint(format!("https://{account}.r2.cloudflarestorage.com")),
        };
        Ok(Arc::new(builder.build().map_err(storage_err)?))
    }
}

/// Where objects are.
#[derive(Debug, Clone)]
enum Place {
    Folder(PathBuf),
    /// One that others may write to as well.
    Shared(Folder),
    Bucket {
        service: Service,
        name: String,
    },
    /// In memory, or whatever else the store is.
    Other,
}

type BlockKey = (Arc<str>, u64);
/// A range GET in progress, shared by everyone waiting on its blocks.
type Fetch = futures::future::Shared<futures::future::BoxFuture<'static, std::result::Result<Bytes, String>>>;
type Inflight = std::sync::Mutex<std::collections::HashMap<BlockKey, (Fetch, usize)>>;

/// Joins consecutive blocks and cuts `len` bytes starting `offset` into the
/// first.
fn assemble(blocks: Vec<Bytes>, offset: usize, len: usize) -> Bytes {
    let mut out = BytesMut::with_capacity(len);
    for (i, block) in blocks.into_iter().enumerate() {
        let lo = if i == 0 { offset } else { 0 };
        let hi = block.len().min(lo + (len - out.len()));
        out.extend_from_slice(&block[lo..hi]);
    }
    out.freeze()
}

/// Threads that do nothing but talk to the storage, for the whole process.
///
/// Queries read splits from threads that may block, and wait there. What they
/// wait for needs such threads as well: a local file is read on one, and the
/// address of a bucket is looked up on one. If both took theirs from the same
/// pool, enough queries at once would leave none for the reads all of them
/// wait for, and that would be the end of it.
fn requests() -> &'static Runtime {
    static REQUESTS: OnceLock<Runtime> = OnceLock::new();
    REQUESTS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        let mut builder = Builder::new_multi_thread();
        let builder = builder.worker_threads(cores.clamp(2, 4)).thread_name("storage").enable_all();
        builder.build().expect("the threads that talk to the storage can be started")
    })
}

/// A request that is given up when nobody waits for it any more.
struct Request<T>(JoinHandle<Result<T>>);

impl<T> Drop for Request<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Carries out a request on the threads there are for that.
async fn apart<T: Send + 'static>(work: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
    let mut request = Request(requests().spawn(work));
    (&mut request.0).await.map_err(storage_err)?
}

#[derive(Clone)]
pub struct Storage {
    store: Arc<dyn ObjectStore>,
    place: Arc<Place>,
    /// Key prefix inside the bucket, without leading or trailing slash.
    prefix: Arc<str>,
    options: StorageOptions,
    counters: Arc<Counters>,
    blocks: moka::sync::Cache<BlockKey, Bytes>,
    inflight: Arc<Inflight>,
    rng: Arc<AtomicU64>,
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Storage({}, prefix={:?})", self.store, self.prefix)
    }
}

impl Storage {
    /// Opens storage from a URI:
    ///
    /// - `file:///abs/path` or a bare path: local directory
    /// - `memory://`: in-process, for tests
    /// - `s3://bucket/prefix`: credentials, region and endpoint from `AWS_*` env
    /// - `r2://account-id/bucket/prefix`: Cloudflare R2, credentials from `AWS_*` env
    pub fn from_uri(uri: &str, options: StorageOptions) -> Result<Self> {
        if uri == "memory://" {
            Ok(Self::new(Arc::new(InMemory::new()), "", options))
        } else if let Some(rest) = uri.strip_prefix("s3://") {
            let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
            Self::in_bucket(Service::S3, bucket, prefix, options)
        } else if let Some(rest) = uri.strip_prefix("r2://") {
            let mut parts = rest.splitn(3, '/');
            let (Some(account), Some(bucket)) = (parts.next(), parts.next()) else {
                return Err(Error::invalid("r2 uri must be r2://account-id/bucket[/prefix]"));
            };
            let service = Service::R2 { account: account.to_string() };
            Self::in_bucket(service, bucket, parts.next().unwrap_or(""), options)
        } else {
            let dir = uri.strip_prefix("file://").unwrap_or(uri);
            std::fs::create_dir_all(dir).map_err(storage_err)?;
            let fs = LocalFileSystem::new_with_prefix(dir).map_err(storage_err)?.with_automatic_cleanup(true);
            let place = Place::Folder(std::path::Path::new(dir).canonicalize().map_err(storage_err)?);
            Ok(Self::new(Arc::new(fs), "", options).at(place))
        }
    }

    fn in_bucket(service: Service, name: &str, prefix: &str, options: StorageOptions) -> Result<Self> {
        let store = service.open(name)?;
        let place = Place::Bucket { service, name: name.to_string() };
        Ok(Self::new(store, prefix.trim_matches('/'), options).at(place))
    }

    fn at(self, place: Place) -> Self {
        Self { place: place.into(), ..self }
    }

    /// Opens a folder that has to be there, in another one or the same, that
    /// has to stay there. Links are not followed, and what is written is on
    /// the disk once a request returns.
    pub fn in_folder(
        dir: &std::path::Path,
        within: &std::path::Path,
        options: StorageOptions,
    ) -> Result<Self> {
        let folder = Folder::open(dir, within).map_err(storage_err)?;
        Ok(Self::new(Arc::new(folder.clone()), "", options).at(Place::Shared(folder)))
    }

    /// Opens a bucket of whoever has this one, with the credentials that
    /// this one is opened with, or of S3 if this is no bucket.
    pub fn other_bucket(&self, name: &str, prefix: &str, options: StorageOptions) -> Result<Self> {
        match &*self.place {
            Place::Bucket { name: own, .. } if own == name => Ok(self.beside(prefix, options)),
            Place::Bucket { service, .. } => Self::in_bucket(service.clone(), name, prefix, options),
            _ => Self::in_bucket(Service::S3, name, prefix, options),
        }
    }

    /// The same store under another prefix. Copying between the two is done
    /// by the store.
    pub fn beside(&self, prefix: &str, options: StorageOptions) -> Self {
        let place = Place::clone(&self.place);
        Self::new(self.store.clone(), prefix.trim_matches('/'), options).at(place)
    }

    /// The folder, if this is one.
    pub fn folder(&self) -> Option<&std::path::Path> {
        match &*self.place {
            Place::Folder(path) => Some(path),
            Place::Shared(folder) => Some(folder.root()),
            _ => None,
        }
    }

    /// The name of the bucket, if this is in one.
    pub fn bucket(&self) -> Option<&str> {
        match &*self.place {
            Place::Bucket { name, .. } => Some(name),
            _ => None,
        }
    }

    /// Without a slash at either end.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    fn shares_store_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.store, &other.store)
    }

    pub fn new(store: Arc<dyn ObjectStore>, prefix: &str, options: StorageOptions) -> Self {
        let blocks = moka::sync::Cache::builder()
            .max_capacity(options.cache_bytes)
            .weigher(|_k: &BlockKey, v: &Bytes| v.len().try_into().unwrap_or(u32::MAX))
            .build();
        Self {
            store,
            place: Place::Other.into(),
            prefix: prefix.into(),
            options,
            counters: Arc::default(),
            blocks,
            inflight: Arc::default(),
            rng: Arc::new(AtomicU64::new(0x9E37_79B9_7F4A_7C15)),
        }
    }

    pub fn stats(&self) -> StorageStats {
        let c = &self.counters;
        StorageStats {
            gets: c.gets.load(Relaxed),
            get_bytes: c.get_bytes.load(Relaxed),
            puts: c.puts.load(Relaxed),
            put_bytes: c.put_bytes.load(Relaxed),
            lists: c.lists.load(Relaxed),
            deletes: c.deletes.load(Relaxed),
            cache_hit_blocks: c.cache_hit_blocks.load(Relaxed),
            cache_miss_blocks: c.cache_miss_blocks.load(Relaxed),
        }
    }

    /// Drops every cached block, so the next reads are cold.
    pub fn clear_cache(&self) {
        self.blocks.invalidate_all();
        self.blocks.run_pending_tasks();
    }

    fn full(&self, key: &str) -> Path {
        if self.prefix.is_empty() { Path::from(key) } else { Path::from(format!("{}/{key}", self.prefix)) }
    }

    fn relative(&self, path: &Path) -> String {
        let s = path.as_ref();
        if self.prefix.is_empty() {
            s.to_string()
        } else {
            s.strip_prefix(&*self.prefix).map(|r| r.trim_start_matches('/')).unwrap_or(s).to_string()
        }
    }

    /// Sleeps for a sample from a long-tailed distribution whose median is
    /// about `1.09 * base` and whose p99 is about `2.5 * base`.
    async fn simulate(&self, factor: f64) {
        let base = self.options.simulated_latency;
        if base.is_zero() {
            return;
        }
        // xorshift64*: cheap, and statistical quality is irrelevant here.
        let mut x = self.rng.load(Relaxed);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng.store(x, Relaxed);
        let u = ((x >> 11) as f64 / (1u64 << 53) as f64).max(1e-9);
        let scale = 0.85 + 0.35 * -u.ln();
        tokio::time::sleep(base.mul_f64(scale * factor)).await;
    }

    pub async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        self.simulate(1.6).await;
        self.counters.puts.fetch_add(1, Relaxed);
        self.counters.put_bytes.fetch_add(data.len() as u64, Relaxed);
        let (store, path) = (self.store.clone(), self.full(key));
        apart(async move {
            if data.len() <= MULTIPART_THRESHOLD {
                store.put(&path, PutPayload::from(data)).await.map_err(storage_err)?;
                return Ok(());
            }
            let upload = store.put_multipart(&path).await.map_err(storage_err)?;
            let mut writer = WriteMultipart::new_with_chunk_size(upload, MULTIPART_CHUNK);
            let mut offset = 0;
            while offset < data.len() {
                let end = (offset + MULTIPART_CHUNK).min(data.len());
                writer.wait_for_capacity(4).await.map_err(storage_err)?;
                writer.put(data.slice(offset..end));
                offset = end;
            }
            writer.finish().await.map_err(storage_err)?;
            Ok(())
        })
        .await
    }

    /// Uploads a local file, reading it in parts so memory use stays at a
    /// few part-sized buffers however large the file is.
    pub async fn put_file(&self, key: &str, file: &std::path::Path) -> Result<Contents> {
        let (storage, key, file) = (self.clone(), key.to_string(), file.to_path_buf());
        apart(async move { storage.upload(&key, &file).await }).await
    }

    async fn upload(&self, key: &str, file: &std::path::Path) -> Result<Contents> {
        use tokio::io::AsyncReadExt;
        let mut source = tokio::fs::File::open(file).await.map_err(storage_err)?;
        let size = source.metadata().await.map_err(storage_err)?.len();
        if size <= MULTIPART_THRESHOLD as u64 {
            let mut data = Vec::with_capacity(size as usize);
            source.read_to_end(&mut data).await.map_err(storage_err)?;
            let contents = Contents::of(&data);
            self.put(key, Bytes::from(data)).await?;
            return Ok(contents);
        }
        self.simulate(1.6).await;
        self.counters.puts.fetch_add(1, Relaxed);
        self.counters.put_bytes.fetch_add(size, Relaxed);
        let upload = self.store.put_multipart(&self.full(key)).await.map_err(storage_err)?;
        let mut writer = WriteMultipart::new_with_chunk_size(upload, MULTIPART_CHUNK);
        let mut checksum = crc32fast::Hasher::new();
        let mut size = 0;
        loop {
            let mut part = BytesMut::with_capacity(MULTIPART_CHUNK);
            while part.len() < MULTIPART_CHUNK {
                if source.read_buf(&mut part).await.map_err(storage_err)? == 0 {
                    break;
                }
            }
            if part.is_empty() {
                break;
            }
            checksum.update(&part);
            size += part.len() as u64;
            writer.wait_for_capacity(2).await.map_err(storage_err)?;
            writer.put(part.freeze());
        }
        writer.finish().await.map_err(storage_err)?;
        Ok(Contents { size, crc32: checksum.finalize() })
    }

    /// Downloads a whole object to a local file without buffering it in
    /// memory. Returns its size, or `None` if the object does not exist.
    pub async fn download(&self, key: &str, file: &std::path::Path) -> Result<Option<u64>> {
        let (storage, key, file) = (self.clone(), key.to_string(), file.to_path_buf());
        apart(async move { storage.download_to(&key, &file).await }).await
    }

    async fn download_to(&self, key: &str, file: &std::path::Path) -> Result<Option<u64>> {
        use tokio::io::AsyncWriteExt;
        self.simulate(1.0).await;
        self.counters.gets.fetch_add(1, Relaxed);
        let result = match self.store.get(&self.full(key)).await {
            Ok(result) => result,
            Err(object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(storage_err(e)),
        };
        let mut target = tokio::fs::File::create(file).await.map_err(storage_err)?;
        let mut stream = result.into_stream();
        let mut size = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(storage_err)?;
            size += chunk.len() as u64;
            target.write_all(&chunk).await.map_err(storage_err)?;
        }
        target.flush().await.map_err(storage_err)?;
        self.counters.get_bytes.fetch_add(size, Relaxed);
        Ok(Some(size))
    }

    /// Writes `data` only if `key` does not exist. Returns `false` if it does.
    /// This is the primitive every commit is built on.
    pub async fn put_if_absent(&self, key: &str, data: Bytes) -> Result<bool> {
        self.simulate(1.6).await;
        self.counters.puts.fetch_add(1, Relaxed);
        self.counters.put_bytes.fetch_add(data.len() as u64, Relaxed);
        let opts = PutOptions { mode: PutMode::Create, ..Default::default() };
        let (store, path) = (self.store.clone(), self.full(key));
        apart(async move {
            match store.put_opts(&path, PutPayload::from(data), opts).await {
                Ok(_) => Ok(true),
                Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
                Err(e) => Err(storage_err(e)),
            }
        })
        .await
    }

    /// Whole object, or `None` if it does not exist.
    pub async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.simulate(1.0).await;
        self.counters.gets.fetch_add(1, Relaxed);
        let (store, path) = (self.store.clone(), self.full(key));
        let found = apart(async move {
            match store.get(&path).await {
                Ok(found) => found.bytes().await.map(Some).map_err(storage_err),
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(e) => Err(storage_err(e)),
            }
        });
        let found = found.await?;
        let size = found.as_ref().map_or(0, Bytes::len);
        self.counters.get_bytes.fetch_add(size as u64, Relaxed);
        Ok(found)
    }

    /// One uncached range GET.
    pub async fn get_range(&self, key: &str, range: Range<u64>) -> Result<Bytes> {
        self.simulate(1.0).await;
        self.counters.gets.fetch_add(1, Relaxed);
        let opts = GetOptions { range: Some(GetRange::Bounded(range)), ..Default::default() };
        let (store, path) = (self.store.clone(), self.full(key));
        let bytes = apart(async move {
            let result = store.get_opts(&path, opts).await.map_err(storage_err)?;
            result.bytes().await.map_err(storage_err)
        });
        let bytes = bytes.await?;
        self.counters.get_bytes.fetch_add(bytes.len() as u64, Relaxed);
        Ok(bytes)
    }

    /// Reads `range` from the block cache alone. `None` unless every block
    /// it touches is cached. Synchronous, for callers that cannot await.
    pub fn cached(&self, key: &Arc<str>, file_len: u64, range: Range<u64>) -> Option<Bytes> {
        if range.start >= range.end || range.end > file_len {
            return None;
        }
        let bs = self.options.block_size;
        let first = range.start / bs;
        let last = (range.end - 1) / bs;
        let offset = (range.start - first * bs) as usize;
        let len = (range.end - range.start) as usize;
        if first == last {
            let block = self.blocks.get(&(key.clone(), first))?;
            self.counters.cache_hit_blocks.fetch_add(1, Relaxed);
            return Some(block.slice(offset..offset + len));
        }
        let blocks: Vec<Bytes> =
            (first..=last).map(|i| self.blocks.get(&(key.clone(), i))).collect::<Option<_>>()?;
        self.counters.cache_hit_blocks.fetch_add(blocks.len() as u64, Relaxed);
        Some(assemble(blocks, offset, len))
    }

    /// Reads `range` of an immutable object through the block cache.
    ///
    /// Missing blocks are fetched with one GET per contiguous run, and a
    /// block another reader is already fetching is waited for, not fetched
    /// again. `file_len` must be the object's true length so the last block
    /// is sized correctly.
    pub async fn read_cached(&self, key: &Arc<str>, file_len: u64, range: Range<u64>) -> Result<Bytes> {
        if range.start >= range.end {
            return Ok(Bytes::new());
        }
        if range.end > file_len {
            return Err(Error::Storage(format!("read {range:?} past end of {key} ({file_len} bytes)")));
        }
        let bs = self.options.block_size;
        let first = range.start / bs;
        let last = (range.end - 1) / bs;

        let mut blocks: Vec<Option<Bytes>> =
            (first..=last).map(|i| self.blocks.get(&(key.clone(), i))).collect();
        let missing = blocks.iter().filter(|b| b.is_none()).count() as u64;
        self.counters.cache_miss_blocks.fetch_add(missing, Relaxed);
        self.counters.cache_hit_blocks.fetch_add(blocks.len() as u64 - missing, Relaxed);

        if missing > 0 {
            // For each missing block: the fetch that will deliver it, and
            // the block's position within that fetch.
            let mut waits: Vec<(usize, Fetch, usize)> = Vec::new();
            {
                let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                let mut i = 0;
                while i < blocks.len() {
                    if blocks[i].is_some() {
                        i += 1;
                        continue;
                    }
                    let block = first + i as u64;
                    if let Some((fetch, at)) = inflight.get(&(key.clone(), block)) {
                        waits.push((i, fetch.clone(), *at));
                        i += 1;
                        continue;
                    }
                    // A run of neighbours nobody has or is fetching: one GET.
                    let mut len = 1;
                    while i + len < blocks.len()
                        && blocks[i + len].is_none()
                        && !inflight.contains_key(&(key.clone(), block + len as u64))
                    {
                        len += 1;
                    }
                    let fetch = self.fetch_run(key.clone(), file_len, block, len);
                    for j in 0..len {
                        inflight.insert((key.clone(), block + j as u64), (fetch.clone(), j));
                        waits.push((i + j, fetch.clone(), j));
                    }
                    i += len;
                }
            }
            let fetched = futures::future::join_all(waits.iter().map(|(_, fetch, _)| fetch.clone())).await;
            for ((i, _, at), data) in waits.into_iter().zip(fetched) {
                let data = data.map_err(Error::Storage)?;
                let lo = at * bs as usize;
                let hi = (lo + bs as usize).min(data.len());
                if lo >= hi {
                    return Err(Error::Storage(format!("short read of {key}")));
                }
                blocks[i] = Some(data.slice(lo..hi));
            }
        }

        let offset = (range.start - first * bs) as usize;
        let len = (range.end - range.start) as usize;
        let mut blocks: Vec<Bytes> = blocks.into_iter().map(|b| b.expect("block fetched above")).collect();
        if blocks.len() == 1 {
            return Ok(blocks.pop().expect("length checked").slice(offset..offset + len));
        }
        Ok(assemble(blocks, offset, len))
    }

    /// One GET for `len` blocks starting at `block`, shared by every reader
    /// that needs any of them. On completion it caches the blocks and
    /// withdraws itself from the in-flight table.
    fn fetch_run(&self, key: Arc<str>, file_len: u64, block: u64, len: usize) -> Fetch {
        use futures::FutureExt;
        let this = self.clone();
        async move {
            let bs = this.options.block_size;
            let from = block * bs;
            let to = ((block + len as u64) * bs).min(file_len);
            let result = this.get_range(&key, from..to).await.map_err(|e| e.to_string());
            if let Ok(data) = &result {
                for j in 0..len {
                    let lo = j * bs as usize;
                    let hi = (lo + bs as usize).min(data.len());
                    if lo < hi {
                        this.blocks.insert((key.clone(), block + j as u64), data.slice(lo..hi));
                    }
                }
            }
            let mut inflight = this.inflight.lock().unwrap_or_else(|e| e.into_inner());
            for j in 0..len {
                inflight.remove(&(key.clone(), block + j as u64));
            }
            result
        }
        .boxed()
        .shared()
    }

    /// Objects under `prefix`, in key order. With `after`, only keys greater
    /// than it, which makes "anything newer than what I have?" cheap.
    pub async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<ObjectInfo>> {
        self.simulate(1.0).await;
        self.counters.lists.fetch_add(1, Relaxed);
        let (storage, prefix, after) = (self.clone(), self.full(prefix), after.map(|key| self.full(key)));
        let out = apart(async move {
            let stream = match after {
                Some(key) => storage.store.list_with_offset(Some(&prefix), &key),
                None => storage.store.list(Some(&prefix)),
            };
            let found = stream.map_ok(|m| ObjectInfo {
                path: storage.relative(&m.location),
                size: m.size,
                modified_at_ms: modified_at(&m),
                tag: m.e_tag,
            });
            found.try_collect::<Vec<_>>().await.map_err(storage_err)
        });
        let mut out = out.await?;
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Immediate child "directories" of `prefix`.
    pub async fn list_dirs(&self, prefix: &str) -> Result<Vec<String>> {
        self.simulate(1.0).await;
        self.counters.lists.fetch_add(1, Relaxed);
        let (store, prefix) = (self.store.clone(), self.full(prefix));
        let result =
            apart(async move { store.list_with_delimiter(Some(&prefix)).await.map_err(storage_err) }).await?;
        Ok(result.common_prefixes.iter().filter_map(|p| p.filename().map(str::to_string)).collect())
    }

    /// The keys of some objects, for whoever only wants to know what kind of
    /// thing is here. No more than `most` are looked at, and in a folder what
    /// cannot be looked into is left out: a disk often has such in its root.
    pub async fn sample(&self, most: usize) -> Result<Vec<String>> {
        if matches!(&*self.place, Place::Shared(_)) {
            return self.in_own_folder(move |folder| folder.sample(most)).await;
        }
        self.simulate(1.0).await;
        self.counters.lists.fetch_add(1, Relaxed);
        let (storage, prefix) = (self.clone(), self.full(""));
        apart(async move {
            let found = storage.store.list(Some(&prefix)).take(most);
            found.map_ok(|m| storage.relative(&m.location)).try_collect().await.map_err(storage_err)
        })
        .await
    }

    /// Files under a prefix that somebody has begun to write, and is still at
    /// or was stopped. Only a folder has them: a bucket keeps the parts of an
    /// upload to itself.
    pub async fn unfinished(&self, prefix: &str) -> Result<Vec<Unfinished>> {
        let prefix = prefix.to_string();
        self.in_own_folder(move |folder| folder.unfinished(&prefix)).await
    }

    pub async fn remove_unfinished(&self, files: Vec<Unfinished>) -> Result<()> {
        let remove = move |folder: &Folder| files.iter().try_for_each(|file| folder.remove_unfinished(file));
        self.in_own_folder(remove).await
    }

    async fn in_own_folder<T: Default + Send + 'static>(
        &self,
        work: impl FnOnce(&Folder) -> object_store::Result<T> + Send + 'static,
    ) -> Result<T> {
        let Place::Shared(folder) = Place::clone(&self.place) else { return Ok(T::default()) };
        let work = requests().spawn_blocking(move || work(&folder));
        work.await.map_err(storage_err)?.map_err(storage_err)
    }

    /// Has the store copy an object of `size` bytes.
    pub async fn copy(&self, from: &str, to: &str, size: u64) -> Result<()> {
        self.simulate(1.6).await;
        self.counters.puts.fetch_add(1, Relaxed);
        let (store, from, to) = (self.store.clone(), self.full(from), self.full(to));
        apart(async move {
            match size {
                0..=LARGEST_COPY => store.copy(&from, &to).await.map_err(storage_err),
                _ => carry(&*store, &from, &*store, &to, &Pace::default()).await.map(|_| ()),
            }
        })
        .await
    }

    /// Copies an object of `size` bytes from another storage. If both are in
    /// the same store that does it, and nobody has seen what is in there.
    /// Else the bytes pass through here, as fast as `pace` lets them.
    pub async fn copy_from(
        &self,
        source: &Self,
        from: &str,
        to: &str,
        size: u64,
        pace: &Arc<Pace>,
    ) -> Result<Option<Contents>> {
        if self.shares_store_with(source) && size <= LARGEST_COPY {
            self.simulate(1.6).await;
            self.counters.puts.fetch_add(1, Relaxed);
            let (store, from, to) = (self.store.clone(), source.full(from), self.full(to));
            apart(async move { store.copy(&from, &to).await.map_err(storage_err) }).await?;
            return Ok(None);
        }
        self.carry_from(source, from, to, pace).await.map(Some)
    }

    async fn carry_from(&self, source: &Self, from: &str, to: &str, pace: &Arc<Pace>) -> Result<Contents> {
        self.simulate(2.6).await;
        source.counters.gets.fetch_add(1, Relaxed);
        self.counters.puts.fetch_add(1, Relaxed);
        let (here, there, pace) = (self.store.clone(), source.store.clone(), pace.clone());
        let (from, to) = (source.full(from), self.full(to));
        let carried = apart(async move { carry(&*there, &from, &*here, &to, &pace).await }).await?;
        source.counters.get_bytes.fetch_add(carried.size, Relaxed);
        self.counters.put_bytes.fetch_add(carried.size, Relaxed);
        Ok(carried)
    }

    /// Reads all of an object to see what is in it.
    pub async fn contents(&self, key: &str, pace: &Arc<Pace>) -> Result<Option<Contents>> {
        self.simulate(1.0).await;
        self.counters.gets.fetch_add(1, Relaxed);
        let (store, path, pace) = (self.store.clone(), self.full(key), pace.clone());
        let read = apart(async move {
            let found = match store.get(&path).await {
                Ok(found) => found,
                Err(object_store::Error::NotFound { .. }) => return Ok(None),
                Err(e) => return Err(storage_err(e)),
            };
            let mut checksum = crc32fast::Hasher::new();
            let mut size = 0;
            let mut chunks = found.into_stream();
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk.map_err(storage_err)?;
                checksum.update(&chunk);
                size += chunk.len() as u64;
                pace.take(chunk.len() as u64).await;
            }
            Ok(Some(Contents { size, crc32: checksum.finalize() }))
        });
        let read = read.await?;
        self.counters.get_bytes.fetch_add(read.map_or(0, |read| read.size), Relaxed);
        Ok(read)
    }

    /// The time in milliseconds by the clock of the store, which all nodes
    /// share. A local folder has that of the machine.
    pub async fn now(&self) -> Result<u64> {
        self.put(CLOCK, Bytes::new()).await?;
        let (store, path) = (self.store.clone(), self.full(CLOCK));
        apart(async move { store.head(&path).await.map(|meta| modified_at(&meta)).map_err(storage_err) })
            .await
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        self.counters.deletes.fetch_add(1, Relaxed);
        let (store, path) = (self.store.clone(), self.full(key));
        apart(async move {
            match store.delete(&path).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
                Err(e) => Err(storage_err(e)),
            }
        })
        .await
    }

    /// Deletes objects, many at a time. One that cannot be deleted does not
    /// keep the others; the first error is returned once all were tried.
    pub async fn delete_all(&self, keys: Vec<String>) -> Result<()> {
        let deletions = keys.into_iter().map(|key| async move { self.delete(&key).await });
        let mut deletions = futures::stream::iter(deletions).buffer_unordered(DELETES_AT_ONCE);
        let mut outcome = Ok(());
        while let Some(result) = deletions.next().await {
            outcome = outcome.and(result);
        }
        outcome
    }
}

fn modified_at(meta: &object_store::ObjectMeta) -> u64 {
    u64::try_from(meta.last_modified.timestamp_millis()).unwrap_or(0)
}

/// Copies an object by reading and writing it.
async fn carry(
    source: &dyn ObjectStore,
    from: &Path,
    target: &dyn ObjectStore,
    to: &Path,
    pace: &Pace,
) -> Result<Contents> {
    let found = source.get(from).await.map_err(storage_err)?;
    let expected = found.meta.size;
    if expected <= MULTIPART_THRESHOLD as u64 {
        pace.take(expected).await;
        let data = found.bytes().await.map_err(storage_err)?;
        let contents = Contents::of(&data);
        all_of_it(from, expected, contents.size)?;
        target.put(to, PutPayload::from(data)).await.map_err(storage_err)?;
        return Ok(contents);
    }
    let upload = target.put_multipart(to).await.map_err(storage_err)?;
    let mut writer = WriteMultipart::new_with_chunk_size(upload, MULTIPART_CHUNK);
    let mut checksum = crc32fast::Hasher::new();
    let mut size = 0;
    let carried = async {
        let mut chunks = found.into_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(storage_err)?;
            pace.take(chunk.len() as u64).await;
            checksum.update(&chunk);
            size += chunk.len() as u64;
            writer.wait_for_capacity(4).await.map_err(storage_err)?;
            writer.write(&chunk);
        }
        all_of_it(from, expected, size)
    };
    if let Err(error) = carried.await {
        // What has been uploaded would be kept, and paid for.
        let _ = writer.abort().await;
        return Err(error);
    }
    writer.finish().await.map_err(storage_err)?;
    Ok(Contents { size, crc32: checksum.finalize() })
}

fn all_of_it(key: &Path, expected: u64, read: u64) -> Result<()> {
    match expected == read {
        true => Ok(()),
        false => Err(Error::Storage(format!("[{key}] ended after {read} of its {expected} bytes"))),
    }
}

/// Objects deleted at once by [`Storage::delete_all`].
const DELETES_AT_ONCE: usize = 32;

fn storage_err(e: impl std::fmt::Display) -> Error {
    Error::Storage(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(block_size: u64) -> Storage {
        Storage::from_uri("memory://", StorageOptions { block_size, ..Default::default() }).unwrap()
    }

    #[tokio::test]
    async fn put_if_absent_is_exclusive() {
        let s = mem(16);
        assert!(s.put_if_absent("a", Bytes::from_static(b"1")).await.unwrap());
        assert!(!s.put_if_absent("a", Bytes::from_static(b"2")).await.unwrap());
        assert_eq!(s.get("a").await.unwrap().unwrap(), "1");
        assert!(s.get("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cached_reads_match_and_coalesce() {
        let s = mem(8);
        let data: Vec<u8> = (0..100u8).collect();
        s.put("f", Bytes::from(data.clone())).await.unwrap();
        let key: Arc<str> = "f".into();
        for range in [0..100u64, 3..5, 7..9, 8..16, 95..100, 0..1, 13..77] {
            let got = s.read_cached(&key, 100, range.clone()).await.unwrap();
            assert_eq!(&got[..], &data[range.start as usize..range.end as usize]);
        }
        // The first read fetched everything in a single GET; the rest were hits.
        assert_eq!(s.stats().gets, 1);

        s.clear_cache();
        s.read_cached(&key, 100, 8..16).await.unwrap(); // block 1
        s.read_cached(&key, 100, 24..32).await.unwrap(); // block 3
        let before = s.stats().gets;
        // Blocks 0..=4: two cached, so runs are [0], [2], [4].
        s.read_cached(&key, 100, 0..40).await.unwrap();
        assert_eq!(s.stats().gets - before, 3);
    }

    #[tokio::test]
    async fn concurrent_readers_share_one_fetch_per_block() {
        let options = StorageOptions {
            block_size: 8,
            simulated_latency: Duration::from_millis(20),
            ..Default::default()
        };
        let s = Storage::from_uri("memory://", options).unwrap();
        let data: Vec<u8> = (0..100u8).collect();
        s.put("f", Bytes::from(data.clone())).await.unwrap();
        let key: Arc<str> = "f".into();
        assert!(s.cached(&key, 100, 0..40).is_none());

        // Two readers of the same range: one GET.
        let (a, b) = tokio::join!(s.read_cached(&key, 100, 0..40), s.read_cached(&key, 100, 0..40));
        assert_eq!((&a.unwrap()[..], &b.unwrap()[..]), (&data[0..40], &data[0..40]));
        assert_eq!(s.stats().gets, 1);

        // Overlapping ranges: the second waits for the shared block and
        // fetches only what nobody is fetching.
        s.clear_cache();
        let (a, b) = tokio::join!(s.read_cached(&key, 100, 40..56), s.read_cached(&key, 100, 50..75));
        assert_eq!((&a.unwrap()[..], &b.unwrap()[..]), (&data[40..56], &data[50..75]));
        assert_eq!(s.stats().gets, 3);

        // Once cached, reads need neither a request nor the runtime.
        assert_eq!(&s.cached(&key, 100, 41..70).unwrap()[..], &data[41..70]);
        assert_eq!(&s.cached(&key, 100, 49..50).unwrap()[..], &data[49..50]);
        assert!(s.cached(&key, 100, 70..90).is_none());
        assert!(s.cached(&key, 100, 90..101).is_none());
        assert_eq!(s.stats().gets, 3);
    }

    #[tokio::test]
    async fn a_failed_fetch_fails_every_waiter_and_can_be_retried() {
        let s = mem(8);
        let key: Arc<str> = "late".into();
        // The object does not exist yet: both readers see the error.
        let (a, b) = tokio::join!(s.read_cached(&key, 16, 0..16), s.read_cached(&key, 16, 0..16));
        assert!(a.is_err() && b.is_err());
        s.put("late", Bytes::from(vec![7u8; 16])).await.unwrap();
        assert_eq!(&s.read_cached(&key, 16, 0..16).await.unwrap()[..], &[7u8; 16][..]);
    }

    #[tokio::test]
    async fn copies_are_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let uri = format!("file://{}", dir.path().display());
        for s in [mem(8), Storage::from_uri(&uri, StorageOptions::default()).unwrap()] {
            let data: Vec<u8> = (0..MULTIPART_CHUNK + 77).map(|i| (i % 251) as u8).collect();
            s.put("a/x", Bytes::from(data.clone())).await.unwrap();
            s.copy("a/x", "b/y", data.len() as u64).await.unwrap();
            let other = mem(8);
            let pace = Arc::default();
            assert_eq!(s.copy_from(&s.beside("a", s.options.clone()), "x", "c/z", 5, &pace).await, Ok(None));
            let carried = other.copy_from(&s, "a/x", "x", 5, &pace).await.unwrap();
            assert_eq!(carried, Some(Contents::of(&data)));
            assert_eq!(other.contents("x", &pace).await, Ok(carried));
            assert_eq!(other.contents("y", &pace).await, Ok(None));
            s.delete("a/x").await.unwrap();
            for copy in ["b/y", "c/z"] {
                assert!(s.get(copy).await.unwrap().unwrap() == data, "{copy}");
            }
            assert!(s.copy("a/x", "d", 5).await.is_err());
            assert!(s.get("d").await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn list_after_and_dirs() {
        let s = mem(8);
        for k in ["x/m/001", "x/m/002", "x/m/003", "y/m/001"] {
            s.put(k, Bytes::from_static(b"v")).await.unwrap();
        }
        let all = s.list("x/m", None).await.unwrap();
        assert_eq!(all.len(), 3);
        let newer = s.list("x/m", Some("x/m/002")).await.unwrap();
        assert_eq!(newer.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(), ["x/m/003"]);
        let mut dirs = s.list_dirs("").await.unwrap();
        dirs.sort();
        assert_eq!(dirs, ["x", "y"]);
    }

    #[tokio::test]
    async fn read_cached_rejects_out_of_bounds_and_handles_empty() {
        let s = mem(8);
        s.put("f", Bytes::from(vec![7u8; 20])).await.unwrap();
        let key: Arc<str> = "f".into();
        assert!(matches!(s.read_cached(&key, 20, 10..21).await, Err(Error::Storage(_))));
        assert!(s.read_cached(&key, 20, 5..5).await.unwrap().is_empty());
        assert_eq!(s.stats().gets, 0, "neither case should reach the store");
    }

    #[tokio::test]
    async fn last_block_is_short_and_cached() {
        let s = mem(8);
        let data: Vec<u8> = (0..20u8).collect();
        s.put("f", Bytes::from(data.clone())).await.unwrap();
        let key: Arc<str> = "f".into();
        assert_eq!(&s.read_cached(&key, 20, 16..20).await.unwrap()[..], &data[16..]);
        assert_eq!(&s.read_cached(&key, 20, 18..20).await.unwrap()[..], &data[18..]);
        let stats = s.stats();
        assert_eq!((stats.gets, stats.get_bytes), (1, 4));
        assert_eq!((stats.cache_miss_blocks, stats.cache_hit_blocks), (1, 1));
    }

    #[tokio::test]
    async fn clear_cache_makes_reads_cold_again() {
        let s = mem(8);
        s.put("f", Bytes::from(vec![1u8; 8])).await.unwrap();
        let key: Arc<str> = "f".into();
        s.read_cached(&key, 8, 0..8).await.unwrap();
        s.read_cached(&key, 8, 0..8).await.unwrap();
        assert_eq!(s.stats().gets, 1);
        s.clear_cache();
        s.read_cached(&key, 8, 0..8).await.unwrap();
        assert_eq!(s.stats().gets, 2);
    }

    #[tokio::test]
    async fn cache_is_keyed_by_object() {
        let s = mem(8);
        s.put("a", Bytes::from(vec![1u8; 8])).await.unwrap();
        s.put("b", Bytes::from(vec![2u8; 8])).await.unwrap();
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        assert_eq!(s.read_cached(&a, 8, 0..8).await.unwrap()[0], 1);
        assert_eq!(s.read_cached(&b, 8, 0..8).await.unwrap()[0], 2);
    }

    #[tokio::test]
    async fn counters_track_requests_and_bytes() {
        let s = mem(8);
        s.put("a", Bytes::from(vec![0u8; 10])).await.unwrap();
        s.put_if_absent("b", Bytes::from(vec![0u8; 5])).await.unwrap();
        s.get("a").await.unwrap();
        s.get_range("a", 2..6).await.unwrap();
        s.list("", None).await.unwrap();
        s.delete("a").await.unwrap();
        s.delete("a").await.unwrap(); // deleting a missing object is not an error
        let stats = s.stats();
        assert_eq!((stats.puts, stats.put_bytes), (2, 15));
        assert_eq!((stats.gets, stats.get_bytes), (2, 14));
        assert_eq!((stats.lists, stats.deletes), (1, 2));
        assert!(s.get("a").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn local_filesystem_round_trip_including_multipart() {
        let dir = tempfile::tempdir().unwrap();
        let uri = format!("file://{}", dir.path().join("bucket").display());
        let s = Storage::from_uri(&uri, StorageOptions::default()).unwrap();

        // Larger than the multipart threshold, with a recognisable pattern.
        let big: Vec<u8> = (0..MULTIPART_THRESHOLD + 12_345).map(|i| (i % 251) as u8).collect();
        s.put("indexes/x/big", Bytes::from(big.clone())).await.unwrap();
        assert_eq!(s.get("indexes/x/big").await.unwrap().unwrap().len(), big.len());
        let key: Arc<str> = "indexes/x/big".into();
        let range = (MULTIPART_CHUNK as u64 - 10)..(MULTIPART_CHUNK as u64 + 10);
        let got = s.read_cached(&key, big.len() as u64, range.clone()).await.unwrap();
        assert_eq!(&got[..], &big[range.start as usize..range.end as usize]);

        // Put-if-absent holds on a real filesystem too.
        assert!(s.put_if_absent("indexes/x/m/1", Bytes::from_static(b"a")).await.unwrap());
        assert!(!s.put_if_absent("indexes/x/m/1", Bytes::from_static(b"b")).await.unwrap());
        assert_eq!(s.list_dirs("indexes").await.unwrap(), ["x"]);

        // A second handle on the same directory sees the same objects.
        let again = Storage::from_uri(&uri, StorageOptions::default()).unwrap();
        assert_eq!(again.get("indexes/x/m/1").await.unwrap().unwrap(), "a");
        assert_eq!(again.list("missing", None).await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn key_prefix_isolates_tenants() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let a = Storage::new(store.clone(), "tenant-a", StorageOptions::default());
        let b = Storage::new(store, "tenant-b", StorageOptions::default());
        a.put("indexes/logs/f", Bytes::from_static(b"A")).await.unwrap();
        assert!(b.get("indexes/logs/f").await.unwrap().is_none());
        assert!(b.put_if_absent("indexes/logs/f", Bytes::from_static(b"B")).await.unwrap());
        let listed = a.list("indexes", None).await.unwrap();
        assert_eq!(listed.iter().map(|o| o.path.as_str()).collect::<Vec<_>>(), ["indexes/logs/f"]);
        assert_eq!(a.list_dirs("indexes").await.unwrap(), ["logs"]);
    }

    #[tokio::test(start_paused = true)]
    async fn simulated_latency_delays_requests() {
        let options = StorageOptions { simulated_latency: Duration::from_millis(50), ..Default::default() };
        let s = Storage::from_uri("memory://", options).unwrap();
        s.put("f", Bytes::from_static(b"x")).await.unwrap();
        let started = tokio::time::Instant::now();
        for _ in 0..200 {
            s.get("f").await.unwrap();
        }
        let mean = started.elapsed() / 200;
        // The model's mean is 1.2x the configured median.
        assert!(mean > Duration::from_millis(45) && mean < Duration::from_millis(80), "{mean:?}");
    }

    #[test]
    fn uri_parsing() {
        assert!(Storage::from_uri("memory://", StorageOptions::default()).is_ok());
        assert!(matches!(
            Storage::from_uri("r2://only-account", StorageOptions::default()),
            Err(Error::InvalidRequest(_))
        ));
    }

    #[tokio::test]
    async fn files_stream_to_and_from_storage() {
        let dir = tempfile::tempdir().unwrap();
        let s = mem(1 << 20);
        for size in [0usize, 1000, MULTIPART_THRESHOLD + 1, 2 * MULTIPART_CHUNK + MULTIPART_THRESHOLD + 7] {
            let data: Vec<u8> = (0..size).map(|i| (i % 249) as u8).collect();
            let source = dir.path().join("source");
            std::fs::write(&source, &data).unwrap();
            assert_eq!(s.put_file("obj", &source).await, Ok(Contents::of(&data)));
            let target = dir.path().join("target");
            assert_eq!(s.download("obj", &target).await.unwrap(), Some(size as u64));
            assert!(std::fs::read(&target).unwrap() == data, "round trip of {size} bytes");
        }
        assert_eq!(s.download("missing", &dir.path().join("x")).await.unwrap(), None);
        assert!(s.put_file("obj", &dir.path().join("nope")).await.is_err());
    }
}
