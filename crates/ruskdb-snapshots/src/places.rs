//! Where repositories may be.
//!
//! Whoever may make a repository can have a node write all its data there,
//! and read what is there. So the operator says once, when a node is
//! started, which folders and which buckets are for that. Nothing is without
//! being named, not even the bucket the node works with.

use std::path::{Component, Path, PathBuf};

use ruskdb_common::{Error, Result};
use ruskdb_storage::{Storage, StorageOptions};

use crate::neighbours::{Around, Place};

pub const FOLDER_OPTION: &str = "--snapshot-folder";
pub const BUCKET_OPTION: &str = "--snapshot-bucket";

/// Folders below an allowed one, at most.
const DEEPEST: usize = 16;
const LONGEST: usize = 1024;

/// What a cluster keeps under its own prefix. A repository in the same bucket
/// must not get in its way.
pub(crate) const OF_CLUSTER: [&str; 3] = ["indexes", "system", "clock"];

/// Why a repository cannot be where it is to be.
fn refuse<T>(why: String) -> Result<T> {
    Err(Error::invalid(why))
}

/// A bucket, or what begins with a prefix in one.
#[derive(Debug, Clone, PartialEq)]
struct Bucket {
    name: String,
    /// Without a slash at either end.
    prefix: String,
}

#[derive(Debug, Clone)]
struct Folder {
    /// As the operator wrote it, which may lead through links.
    named: PathBuf,
    /// As it really is, without links.
    real: PathBuf,
}

/// Where a repository is, to be compared with others.
#[derive(Debug, Clone, PartialEq)]
pub struct Location(At);

#[derive(Debug, Clone, PartialEq)]
enum At {
    Folder(PathBuf),
    Bucket(Bucket),
}

impl Location {
    /// Whether one of them is in the other. Two at the same place are one
    /// repository with two names.
    pub fn overlaps(&self, other: &Self) -> bool {
        self != other
            && match (&self.0, &other.0) {
                (At::Folder(a), At::Folder(b)) => a.starts_with(b) || b.starts_with(a),
                (At::Bucket(a), At::Bucket(b)) => {
                    a.name == b.name
                        && (within(&a.prefix, &b.prefix).is_some() || within(&b.prefix, &a.prefix).is_some())
                }
                _ => false,
            }
    }
}

/// What the operator has named.
#[derive(Debug, Clone, Default)]
pub struct Allowed {
    folders: Vec<Folder>,
    buckets: Vec<Bucket>,
}

impl Allowed {
    /// Folders have to be there: one that is made up because a disk is not
    /// mounted would take the backups to the wrong place. Buckets are given
    /// as `name` or `name/prefix`.
    pub fn new(folders: &[PathBuf], buckets: &[String]) -> Result<Self> {
        let folder = |folder: &PathBuf| {
            let real = folder.canonicalize().ok().filter(|found| found.is_dir()).ok_or_else(|| {
                Error::invalid(format!(
                    "{FOLDER_OPTION} [{}] is not a folder that can be read",
                    folder.display()
                ))
            })?;
            Ok(Folder { named: folder.clone(), real })
        };
        let bucket = |text: &String| {
            let (name, prefix) = text.split_once('/').unwrap_or((text, ""));
            let prefix = prefix.trim_matches('/');
            check_bucket(name)?;
            check_prefix(prefix)?;
            Ok(Bucket { name: name.to_string(), prefix: prefix.to_string() })
        };
        Ok(Self {
            folders: folders.iter().map(folder).collect::<Result<_>>()?,
            buckets: buckets.iter().map(bucket).collect::<Result<_>>()?,
        })
    }

    /// Where a folder is, without making or opening it.
    pub fn locate_folder(&self, location: &str) -> Result<Location> {
        let (allowed, below) = self.find_folder(location)?;
        let folder: PathBuf = std::iter::once(allowed.to_path_buf()).chain(below).collect();
        // As it is written on the disk, which may not tell `A` from `a`.
        let folder = folder.canonicalize().unwrap_or(folder);
        Ok(Location(At::Folder(folder)))
    }

    pub fn locate_bucket(&self, bucket: &str, prefix: &str) -> Result<Location> {
        let prefix = prefix.trim_matches('/');
        check_bucket(bucket)?;
        check_prefix(prefix)?;
        Ok(Location(At::Bucket(Bucket { name: bucket.to_string(), prefix: prefix.to_string() })))
    }

    /// Opens a folder for a repository, and makes it if it is not there. One
    /// that is not absolute is in the first folder that is allowed.
    pub fn open_folder(&self, location: &str, cluster: &Storage) -> Result<Place> {
        let root = self.make_folder(location)?;
        if let Some(own) = cluster.folder()
            && (root.starts_with(own) || own.starts_with(&root))
        {
            return refuse(format!("location [{location}] is where the cluster keeps its data"));
        }
        let (allowed, _) = self.find_folder(location)?;
        let mut around = Vec::new();
        let mut inner = root.as_path();
        while inner != allowed
            && let (Some(outer), Some(first)) = (inner.parent(), inner.file_name())
        {
            let storage = Storage::in_folder(outer, allowed, uncached())?;
            around.push(Around { storage, first: first.to_string_lossy().into_owned() });
            inner = outer;
        }
        // Nothing of a repository is read more than once in a while.
        Ok(Place { storage: Storage::in_folder(&root, allowed, uncached())?, around })
    }

    fn make_folder(&self, location: &str) -> Result<PathBuf> {
        let (allowed, below) = self.find_folder(location)?;
        let mut at = allowed.to_path_buf();
        for part in below {
            at.push(part);
            let unusable = |why: &dyn std::fmt::Display| {
                Error::Storage(format!("location [{location}] cannot be used: {why}"))
            };
            match std::fs::symlink_metadata(&at) {
                Ok(found) if found.is_symlink() => {
                    return refuse(format!(
                        "location [{location}] leads through a link, and links are not followed"
                    ));
                }
                Ok(found) if found.is_dir() => {}
                Ok(_) => return refuse(format!("location [{location}] leads through a file")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&at) {
                        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                            return Err(unusable(&error));
                        }
                        // Another node may make it at the same moment.
                        _ => {}
                    }
                }
                Err(error) => return Err(unusable(&error)),
            }
        }
        // Whatever has happened since: it is where it says, and allowed.
        let found = at.canonicalize().map_err(|e| Error::Storage(format!("location [{location}]: {e}")))?;
        if !found.starts_with(allowed) {
            return refuse(format!("location [{location}] is not in the folder that is allowed"));
        }
        Ok(found)
    }

    /// The allowed folder that a location is in, and the way from there.
    fn find_folder(&self, location: &str) -> Result<(&Path, Vec<PathBuf>)> {
        if location.is_empty() || location.len() > LONGEST || location.contains('\0') {
            return refuse(format!("a location has 1 to {LONGEST} characters"));
        }
        let outside = || {
            Error::invalid(format!(
                "location [{location}] is in no folder that is allowed for snapshots: the nodes of this cluster have \
                 to be started with {FOLDER_OPTION}{}",
                if self.folders.is_empty() { ", and none is" } else { " for it" }
            ))
        };
        let path = Path::new(location);
        let (allowed, below) = if path.is_absolute() {
            let within = |folder: &Folder| {
                path.strip_prefix(&folder.real).or_else(|_| path.strip_prefix(&folder.named)).ok()
            };
            let found = self.folders.iter().find_map(|folder| Some((folder, within(folder)?)));
            found.ok_or_else(outside)?
        } else {
            (self.folders.first().ok_or_else(outside)?, path)
        };
        let mut parts = Vec::new();
        for part in below.components() {
            match part {
                Component::Normal(part) => parts.push(PathBuf::from(part)),
                Component::CurDir => {}
                _ => return refuse(format!("location [{location}] must not contain [..]")),
            }
        }
        if parts.len() > DEEPEST {
            return refuse(format!("location [{location}] is more than {DEEPEST} folders deep"));
        }
        Ok((&allowed.real, parts))
    }

    /// Opens a bucket, or what begins with a prefix in it, for a repository.
    pub fn open_bucket(&self, bucket: &str, prefix: &str, cluster: &Storage) -> Result<Place> {
        let prefix = prefix.trim_matches('/');
        check_bucket(bucket)?;
        check_prefix(prefix)?;
        let named = |allowed: &&Bucket| allowed.name == bucket && within(prefix, &allowed.prefix).is_some();
        let Some(allowed) = self.buckets.iter().find(named) else {
            return refuse(format!(
                "bucket [{bucket}] with base_path [{prefix}] is not allowed for snapshots: the nodes of this cluster \
                 have to be started with {BUCKET_OPTION} for it"
            ));
        };
        if cluster.bucket() == Some(bucket) && overlap(prefix, cluster.prefix()) {
            return refuse(format!(
                "base_path [{prefix}] in bucket [{bucket}] is where the cluster keeps its data"
            ));
        }
        let storage = cluster.other_bucket(bucket, prefix, uncached())?;
        let around = outer_prefixes(prefix, &allowed.prefix).map(|(outer, first)| {
            let storage = storage.beside(outer, uncached());
            Around { storage, first: first.to_string() }
        });
        Ok(Place { around: around.collect(), storage })
    }

    /// Whether snapshots there are lost with the bucket that they are of.
    pub fn is_beside(repository: &Place, cluster: &Storage) -> bool {
        let bucket = repository.storage.bucket();
        bucket.is_some() && bucket == cluster.bucket()
    }
}

fn uncached() -> StorageOptions {
    StorageOptions { cache_bytes: 0, ..StorageOptions::default() }
}

/// What of a prefix comes after another, if it is in there.
fn within<'a>(prefix: &'a str, outer: &str) -> Option<&'a str> {
    if outer.is_empty() {
        return Some(prefix);
    }
    let rest = prefix.strip_prefix(outer)?;
    if rest.is_empty() { Some(rest) } else { rest.strip_prefix('/') }
}

/// The prefixes that a prefix is in, up to one of them, with the name that
/// follows in it.
fn outer_prefixes<'a>(prefix: &'a str, outermost: &str) -> impl Iterator<Item = (&'a str, &'a str)> {
    let ends = prefix.match_indices('/').map(|(at, _)| (&prefix[..at], &prefix[at + 1..]));
    let all = std::iter::once(("", prefix)).filter(|(_, rest)| !rest.is_empty()).chain(ends);
    let outermost = outermost.len();
    all.filter(move |(outer, _)| outer.len() >= outermost)
        .map(|(outer, rest)| (outer, rest.split('/').next().unwrap_or(rest)))
}

/// Whether a repository would mix with what the cluster has.
fn overlap(repository: &str, cluster: &str) -> bool {
    match within(repository, cluster) {
        Some(rest) => rest.is_empty() || OF_CLUSTER.contains(&rest.split('/').next().unwrap_or("")),
        None => within(cluster, repository).is_some(),
    }
}

fn check_bucket(name: &str) -> Result<()> {
    let fine = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    match (3..=255).contains(&name.len()) && name.chars().all(fine) && !name.contains("..") {
        true => Ok(()),
        false => refuse(format!("[{}] is not the name of a bucket", short(name))),
    }
}

/// Only what every store keeps as it is, and nothing leads upwards.
fn check_prefix(prefix: &str) -> Result<()> {
    let fine = |c: char| c.is_ascii_alphanumeric() || "!-_.*'()".contains(c);
    let part = |part: &str| !part.is_empty() && part != "." && part != ".." && part.chars().all(fine);
    match prefix.is_empty() || (prefix.len() <= LONGEST && prefix.split('/').all(part)) {
        true => Ok(()),
        false => refuse(format!(
            "[{}] cannot be a base_path: it consists of names with letters, digits and !-_.*'() between slashes",
            short(prefix)
        )),
    }
}

fn short(text: &str) -> String {
    text.chars().take(100).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Storage {
        Storage::from_uri("memory://", StorageOptions::default()).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn folders_lead_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (backups, other) = (base.join("backups"), base.join("other"));
        for folder in [&backups, &other] {
            std::fs::create_dir(folder).unwrap();
        }
        std::os::unix::fs::symlink(&other, backups.join("link")).unwrap();
        std::fs::write(backups.join("file"), "").unwrap();
        let none = Allowed::default();
        assert!(none.open_folder("a", &memory()).unwrap_err().to_string().contains(FOLDER_OPTION));
        let allowed = Allowed::new(std::slice::from_ref(&backups), &[]).unwrap();
        let text = |path: &Path| path.to_str().unwrap().to_string();
        for (location, folder) in
            [("a/b", "a/b"), ("./c", "c"), (&*text(&backups.join("d")), "d"), (&*text(&backups), "")]
        {
            let opened = allowed.open_folder(location, &memory()).unwrap();
            assert_eq!(opened.storage.folder().unwrap(), backups.join(folder).as_path(), "{location}");
            let around: Vec<_> = opened.around.iter().rev().map(|around| &*around.first).collect();
            assert_eq!(around.join("/"), folder);
        }
        for location in [
            "",
            "..",
            "../other",
            "a/../../other",
            "a/../b",
            "link",
            "link/a",
            "file",
            "file/a",
            "a\0b",
            "/",
            "/etc",
            &text(&other),
            &text(&base),
            &format!("{}2", text(&backups)),
            &format!("{}/../other", text(&backups)),
            &"a/".repeat(DEEPEST + 1),
            &"a".repeat(LONGEST + 1),
        ] {
            assert!(allowed.open_folder(location, &memory()).is_err(), "{location}");
        }
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        // Not where the cluster is, nor around it.
        let cluster = backups.join("x").join("cluster");
        let cluster = Storage::from_uri(&text(&cluster), StorageOptions::default()).unwrap();
        for (location, fine) in
            [("x/cluster", false), ("x/cluster/a", false), ("x", false), ("x/other", true)]
        {
            assert_eq!(allowed.open_folder(location, &cluster).is_ok(), fine, "{location}");
        }
        assert!(Allowed::new(&[base.join("missing")], &[]).is_err());
        assert!(Allowed::new(&[backups.join("file")], &[]).is_err());
    }

    #[test]
    fn prefixes_are_compared_by_their_parts() {
        for (repository, cluster, mixed) in [
            ("a", "a", true),
            ("a", "a/b", true),
            ("", "a", true),
            ("a", "ab", false),
            ("ab", "a", false),
            ("a/snapshots", "a", false),
            ("a/indexes", "a", true),
            ("a/system/x", "a", true),
            ("snapshots", "", false),
            ("indexes/x", "", true),
            ("", "", true),
        ] {
            assert_eq!(overlap(repository, cluster), mixed, "{repository} {cluster}");
        }
    }

    #[test]
    fn what_a_prefix_is_in() {
        let outer = |prefix, outermost| outer_prefixes(prefix, outermost).collect::<Vec<_>>();
        assert_eq!(outer("a/bc/d", ""), [("", "a"), ("a", "bc"), ("a/bc", "d")]);
        assert_eq!(outer("a/bc/d", "a/bc"), [("a/bc", "d")]);
        assert!(outer("a/bc", "a/bc").is_empty() && outer("", "").is_empty());
    }

    #[test]
    fn repositories_are_in_each_other_or_not() {
        let dir = tempfile::tempdir().unwrap();
        let allowed = Allowed::new(&[dir.path().to_path_buf()], &[]).unwrap();
        let folder = |location| allowed.locate_folder(location).unwrap();
        let bucket = |name, prefix| allowed.locate_bucket(name, prefix).unwrap();
        for (a, b, overlap) in [
            (folder("."), folder("snapshots"), true),
            (folder("a"), folder("a/b/c"), true),
            (folder("a"), folder("./a"), false),
            (folder("a"), folder("ab"), false),
            (bucket("one", ""), bucket("one", "x"), true),
            (bucket("one", "x/"), bucket("one", "x"), false),
            (bucket("one", "x"), bucket("one", "xy"), false),
            (bucket("one", ""), bucket("two", "x"), false),
            (bucket("one", ""), folder("one"), false),
        ] {
            assert_eq!((a.overlaps(&b), b.overlaps(&a)), (overlap, overlap), "{a:?} {b:?}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "nothing is made");
    }

    #[test]
    fn only_buckets_that_were_named() {
        let buckets = ["backups", "shared/of-search/"].map(String::from);
        let allowed = Allowed::new(&[], &buckets).unwrap();
        for (bucket, prefix, named) in [
            ("backups", "", true),
            ("backups", "/a/b/", true),
            ("shared", "of-search", true),
            ("shared", "of-search/a", true),
            ("shared", "of-search2", false),
            ("shared", "", false),
            ("other", "", false),
            ("backups", "a/../b", false),
            ("backups", "a//b", false),
            ("backups", "a b", false),
            ("back/ups", "", false),
            ("..", "", false),
        ] {
            let opened = allowed.open_bucket(bucket, prefix, &memory());
            // Without credentials in the environment a client can be made.
            let refused = matches!(opened, Err(Error::InvalidRequest(_)));
            assert_eq!(refused, !named, "{bucket} {prefix}");
        }
        let refused = allowed.open_bucket("other", "", &memory()).unwrap_err().to_string();
        assert!(refused.contains(BUCKET_OPTION));
        for wrong in ["", "a", "ab/c d", "abc/../d"] {
            assert!(Allowed::new(&[], &[wrong.to_string()]).is_err(), "{wrong}");
        }
    }
}
