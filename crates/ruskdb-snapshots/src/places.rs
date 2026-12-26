//! Where repositories may be.
//!
//! Whoever may make a repository can have a node write all its data there,
//! and read what is there. So the operator says once, when a node is
//! started, which folders and which buckets are for that. Nothing is without
//! being named, not even the bucket the node works with.

use std::path::{Component, Path, PathBuf};

use ruskdb_common::{Error, Result};
use ruskdb_storage::{Storage, StorageOptions};

pub const FOLDER_OPTION: &str = "--snapshot-folder";
pub const BUCKET_OPTION: &str = "--snapshot-bucket";

/// Folders below an allowed one, at most.
const DEEPEST: usize = 16;
const LONGEST: usize = 1024;

/// What a cluster keeps under its own prefix. A repository in the same bucket
/// must not get in its way.
const OF_CLUSTER: [&str; 3] = ["indexes", "system", "clock"];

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

    /// Opens a folder for a repository, and makes it if it is not there. One
    /// that is not absolute is in the first folder that is allowed.
    pub fn open_folder(&self, location: &str, cluster: &Storage) -> Result<Storage> {
        let root = self.make_folder(location)?;
        if let Some(own) = cluster.folder()
            && (root.starts_with(own) || own.starts_with(&root))
        {
            return refuse(format!("location [{location}] is where the cluster keeps its data"));
        }
        // Nothing of a repository is read more than once in a while.
        Storage::in_folder(&root, uncached())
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
    pub fn open_bucket(&self, bucket: &str, prefix: &str, cluster: &Storage) -> Result<Storage> {
        let prefix = prefix.trim_matches('/');
        check_bucket(bucket)?;
        check_prefix(prefix)?;
        let named = |allowed: &Bucket| allowed.name == bucket && within(prefix, &allowed.prefix).is_some();
        if !self.buckets.iter().any(named) {
            return refuse(format!(
                "bucket [{bucket}] with base_path [{prefix}] is not allowed for snapshots: the nodes of this cluster \
                 have to be started with {BUCKET_OPTION} for it"
            ));
        }
        if cluster.bucket() == Some(bucket) && overlap(prefix, cluster.prefix()) {
            return refuse(format!(
                "base_path [{prefix}] in bucket [{bucket}] is where the cluster keeps its data"
            ));
        }
        cluster.other_bucket(bucket, prefix, uncached())
    }

    /// Whether snapshots there are lost with the bucket that they are of.
    pub fn is_beside(repository: &Storage, cluster: &Storage) -> bool {
        repository.bucket().is_some() && repository.bucket() == cluster.bucket()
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
            assert_eq!(opened.folder().unwrap(), backups.join(folder).as_path(), "{location}");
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
