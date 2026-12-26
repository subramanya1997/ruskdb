//! A folder that others may write to as well.

use std::collections::{HashSet, VecDeque};
use std::fs::{DirEntry, ReadDir};
use std::path::{Path as FilePath, PathBuf};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt};
use object_store::local::LocalFileSystem;
use object_store::path::Path;
use object_store::{
    CopyOptions, Error, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};

/// Files in a folder, as long as they are really in it: whatever is reached
/// through a link is refused. Otherwise somebody who may write there, and
/// nowhere else, could have a node read or delete files in other places.
#[derive(Debug, Clone)]
pub(crate) struct Folder {
    files: LocalFileSystem,
    root: PathBuf,
    /// The folder that this one may be in, or be itself.
    within: PathBuf,
}

/// How many folders deep files are looked for: where a repository may be, and
/// what one has in it.
const DEEPEST: usize = 20;

/// The name that an unfinished file was to get: until then it has a number
/// after it.
fn without_number(key: &str) -> Option<&str> {
    let (name, number) = key.rsplit_once('#')?;
    let is_number = !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit());
    (is_number && !name.is_empty() && !name.ends_with('/')).then_some(name)
}

/// See [`Storage::unfinished`](crate::Storage::unfinished).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    /// What it was to be called.
    pub name: String,
    pub size: u64,
    pub modified_at_ms: u64,
    key: String,
}

impl std::fmt::Display for Folder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Folder({})", self.root.display())
    }
}

fn refused(why: String) -> Error {
    Error::Generic { store: "folder", source: why.into() }
}

fn is_a_link(at: &FilePath) -> Error {
    refused(format!("{} is a link, and links are not followed here", at.display()))
}

/// Whether this is a link; what is not there is none.
fn is_link(path: &FilePath) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(found) => Ok(found.is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(refused(format!("cannot look at {}: {error}", path.display()))),
    }
}

impl Folder {
    /// Both folders have to be there. What is written is on the disk once a
    /// request returns, and not only on its way there.
    pub(crate) fn open(root: &FilePath, within: &FilePath) -> Result<Self> {
        let real = |folder: &FilePath| {
            folder.canonicalize().map_err(|e| refused(format!("{}: {e}", folder.display())))
        };
        let (root, within) = (real(root)?, real(within)?);
        if !root.starts_with(&within) {
            return Err(refused(format!("{} is not in {}", root.display(), within.display())));
        }
        let files = LocalFileSystem::new_with_prefix(&root)?.with_automatic_cleanup(true).with_fsync(true);
        Ok(Self { files, root, within })
    }

    pub(crate) fn root(&self) -> &FilePath {
        &self.root
    }

    /// Refuses to go on if this is no longer reached without links, the way it
    /// was when it was opened: whoever may write around it can have put one in
    /// its place, or in that of a folder that it is in. If it is not there it
    /// will be made again, but not if a whole disk is missing.
    fn check_root(&self) -> Result<()> {
        for at in self.root.ancestors() {
            match at.canonicalize() {
                Ok(found) if found == at => return Ok(()),
                Ok(_) => return Err(is_a_link(at)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && at != self.within => {
                    if is_link(at)? {
                        return Err(is_a_link(at));
                    }
                }
                Err(error) => return Err(refused(format!("cannot look at {}: {error}", at.display()))),
            }
        }
        Ok(())
    }

    /// Goes through what is below a prefix, nearest first, with the keys that
    /// files have. Links are not followed.
    fn walk(&self, prefix: &str) -> impl Iterator<Item = Result<(String, DirEntry)>> {
        let failed = |folder: &str, e| refused(format!("cannot look into {folder}: {e}"));
        let mut folders = VecDeque::from([(prefix.to_string(), 0)]);
        let mut open: Option<(ReadDir, String, usize)> = None;
        std::iter::from_fn(move || {
            loop {
                let Some((entries, folder, depth)) = &mut open else {
                    let (folder, depth) = folders.pop_front()?;
                    match std::fs::read_dir(self.root.join(&folder)) {
                        Ok(entries) => open = Some((entries, folder, depth)),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Some(Err(failed(&folder, error))),
                    }
                    continue;
                };
                let (entry, kind) = match entries.next() {
                    None => {
                        open = None;
                        continue;
                    }
                    Some(entry) => match entry.and_then(|entry| Ok((entry.file_type()?, entry))) {
                        Ok((kind, entry)) => (entry, kind),
                        Err(error) => return Some(Err(failed(folder, error))),
                    },
                };
                // No key of ours looks like that.
                let Some(name) = entry.file_name().to_str().map(String::from) else { continue };
                let key = if folder.is_empty() { name } else { format!("{folder}/{name}") };
                if kind.is_dir() && *depth < DEEPEST {
                    folders.push_back((key.clone(), *depth + 1));
                }
                return Some(Ok((key, entry)));
            }
        })
    }

    /// See [`Storage::sample`](crate::Storage::sample).
    pub(crate) fn sample(&self, most: usize) -> Result<Vec<String>> {
        self.check_root()?;
        let found = self.walk("").take(most).filter_map(Result::ok);
        let is_file = |entry: &DirEntry| entry.file_type().is_ok_and(|kind| kind.is_file());
        Ok(found.filter(|(_, entry)| is_file(entry)).map(|(key, _)| key).collect())
    }

    /// The files under a prefix that somebody has begun to write and that do
    /// not have their name yet. A listing leaves them out, so whoever was
    /// stopped leaves them for good.
    pub(crate) fn unfinished(&self, prefix: &str) -> Result<Vec<Unfinished>> {
        self.check_one(&Path::from(prefix))?;
        let mut found = Vec::new();
        for entry in self.walk(prefix) {
            let (key, entry) = entry?;
            let Some(name) = without_number(&key) else { continue };
            // Gone, if it has got its name meanwhile.
            let Some(about) = entry.metadata().ok().filter(|about| about.is_file()) else { continue };
            let modified_at = about.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
            found.push(Unfinished {
                name: name.to_string(),
                size: about.len(),
                modified_at_ms: modified_at.map_or(u64::MAX, |at| at.as_millis() as u64),
                key,
            });
        }
        Ok(found)
    }

    /// Removes such a file, and the folders that are empty then.
    pub(crate) fn remove_unfinished(&self, file: &Unfinished) -> Result<()> {
        self.check_one(&Path::from(file.name.as_str()))?;
        match std::fs::remove_file(self.root.join(&file.key)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(refused(format!("cannot delete {}: {error}", file.key)));
            }
            _ => {}
        }
        let mut folder = FilePath::new(&file.key).parent();
        while let Some(empty) = folder.filter(|folder| !folder.as_os_str().is_empty())
            && std::fs::remove_dir(self.root.join(empty)).is_ok()
        {
            folder = empty.parent();
        }
        Ok(())
    }

    /// Refuses a file that a link leads to, or that is one. Folders that are
    /// `known` not to be links are not looked at again.
    fn check(&self, path: &Path, known: &mut HashSet<PathBuf>) -> Result<()> {
        let mut at = self.root.clone();
        if !known.contains(&at) {
            self.check_root()?;
            known.insert(at.clone());
        }
        for part in path.as_ref().split('/').filter(|part| !part.is_empty()) {
            at.push(part);
            if known.contains(&at) {
                continue;
            }
            if is_link(&at)? {
                return Err(is_a_link(&at));
            }
            known.insert(at.clone());
        }
        Ok(())
    }

    fn check_one(&self, path: &Path) -> Result<()> {
        self.check(path, &mut HashSet::new())
    }
}

#[async_trait]
impl ObjectStore for Folder {
    async fn put_opts(&self, path: &Path, data: PutPayload, options: PutOptions) -> Result<PutResult> {
        self.check_one(path)?;
        self.files.put_opts(path, data, options).await
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        options: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.check_one(path)?;
        self.files.put_multipart_opts(path, options).await
    }

    async fn get_opts(&self, path: &Path, options: GetOptions) -> Result<GetResult> {
        self.check_one(path)?;
        self.files.get_opts(path, options).await
    }

    fn delete_stream(&self, paths: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
        let this = self.clone();
        let checked = paths.and_then(move |path| {
            let checked = this.check_one(&path).map(|()| path);
            futures::future::ready(checked)
        });
        self.files.delete_stream(checked.boxed())
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        let this = self.clone();
        let mut known = HashSet::new();
        let found = self.files.list(prefix).and_then(move |meta| {
            let checked = this.check(&meta.location, &mut known).map(|()| meta);
            futures::future::ready(checked)
        });
        found.boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        if let Some(prefix) = prefix {
            self.check_one(prefix)?;
        }
        let found = self.files.list_with_delimiter(prefix).await?;
        let mut known = HashSet::new();
        for path in found.common_prefixes.iter().chain(found.objects.iter().map(|meta| &meta.location)) {
            self.check(path, &mut known)?;
        }
        Ok(found)
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.check_one(from)?;
        self.check_one(to)?;
        self.files.copy_opts(from, to, options).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use object_store::ObjectStoreExt;

    use super::*;

    #[tokio::test]
    async fn links_lead_nowhere() {
        let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(outside.path().join("secret"), "theirs").unwrap();
        std::fs::create_dir(inside.path().join("real")).unwrap();
        std::fs::write(inside.path().join("real/file"), "ours").unwrap();
        let folder = Folder::open(inside.path(), inside.path()).unwrap();
        let real = Path::from("real/file");
        assert_eq!(folder.get(&real).await.unwrap().bytes().await.unwrap(), "ours");
        assert_eq!(folder.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 1);

        symlink(outside.path(), inside.path().join("away")).unwrap();
        symlink(outside.path().join("secret"), inside.path().join("real/link")).unwrap();
        for path in ["away/secret", "away/new", "real/link"].map(Path::from) {
            assert!(folder.get(&path).await.is_err(), "{path}");
            assert!(folder.put(&path, "x".into()).await.is_err(), "{path}");
            assert!(folder.put_multipart(&path).await.is_err(), "{path}");
            assert!(folder.copy(&real, &path).await.is_err(), "{path}");
            assert!(folder.copy(&path, &Path::from("copy")).await.is_err(), "{path}");
            assert!(folder.delete(&path).await.is_err(), "{path}");
        }
        for prefix in [None, Some(Path::from("away"))] {
            assert!(folder.list(prefix.as_ref()).try_collect::<Vec<_>>().await.is_err(), "{prefix:?}");
            assert!(folder.list_with_delimiter(prefix.as_ref()).await.is_err(), "{prefix:?}");
        }
        let left: Vec<_> =
            std::fs::read_dir(outside.path()).unwrap().map(|it| it.unwrap().file_name()).collect();
        assert_eq!(left, ["secret"]);
        assert_eq!(std::fs::read(outside.path().join("secret")).unwrap(), b"theirs");
        assert!(!inside.path().join("copy").exists());
    }

    /// Whoever may write in the folder that is allowed, and nowhere else, may
    /// do so at any time.
    #[tokio::test]
    async fn a_folder_is_not_replaced_by_a_link() {
        let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (allowed, moved) = (inside.path().join("allowed"), inside.path().join("moved"));
        let key = Path::from("files/one");
        for (root, whose) in [(allowed.join("a/r"), "ours"), (outside.path().join("r"), "theirs")] {
            std::fs::create_dir_all(root.join("files")).unwrap();
            for name in ["files/one", "files/two#1"] {
                std::fs::write(root.join(name), whose).unwrap();
            }
        }
        let folder = Folder::open(&allowed.join("a/r"), &allowed).unwrap();
        let unfinished = folder.unfinished("files").unwrap().remove(0);
        for (replaced, by) in [("a/r", "r"), ("a", "")] {
            let (replaced, by) = (allowed.join(replaced), outside.path().join(by));
            // One that leads nowhere yet is no better.
            for by in [by.clone(), by.join("later")] {
                std::fs::rename(&replaced, &moved).unwrap();
                symlink(&by, &replaced).unwrap();
                assert!(folder.get(&key).await.is_err());
                assert!(folder.put(&Path::from("new"), "x".into()).await.is_err());
                assert!(folder.delete(&key).await.is_err());
                assert!(folder.unfinished("files").is_err() && folder.sample(9).is_err());
                assert!(folder.remove_unfinished(&unfinished).is_err());
                std::fs::remove_file(&replaced).unwrap();
                std::fs::rename(&moved, &replaced).unwrap();
            }
            assert!(folder.list(None).try_collect::<Vec<_>>().await.is_ok());
        }
        symlink(outside.path(), allowed.join("away")).unwrap();
        assert!(Folder::open(&allowed.join("away/r"), &allowed).is_err());
        for name in ["files/one", "files/two#1"] {
            assert_eq!(std::fs::read(outside.path().join("r").join(name)).unwrap(), b"theirs");
        }
        assert_eq!(std::fs::read_dir(outside.path().join("r")).unwrap().count(), 1);

        // One that was removed is empty, and is made again.
        std::fs::remove_dir_all(allowed.join("a")).unwrap();
        assert!(folder.unfinished("files").unwrap().is_empty() && folder.sample(9).unwrap().is_empty());
        folder.put(&key, "again".into()).await.unwrap();
        assert_eq!(folder.get(&key).await.unwrap().bytes().await.unwrap(), "again");
        // But not on another disk, if the one that is meant is missing.
        std::fs::remove_dir_all(&allowed).unwrap();
        assert!(folder.put(&key, "x".into()).await.is_err() && folder.sample(9).is_err());
        assert!(!allowed.exists());
    }

    /// As a disk has it that is used for backups alone.
    #[test]
    fn a_folder_that_nobody_may_look_into_is_not_in_the_way() {
        use std::os::unix::fs::PermissionsExt;

        let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = inside.path();
        std::fs::write(outside.path().join("theirs"), "theirs").unwrap();
        symlink(outside.path(), root.join("away")).unwrap();
        for folder in ["a/b/c", "lost+found"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for name in ["a/b/c/deep", "a/near", "lost+found/x"] {
            std::fs::write(root.join(name), "").unwrap();
        }
        let closed = root.join("lost+found");
        std::fs::set_permissions(&closed, PermissionsExt::from_mode(0o000)).unwrap();
        let folder = Folder::open(root, root).unwrap();
        let mut found = folder.sample(100).unwrap();
        found.retain(|key| key != "lost+found/x"); // An administrator may.
        assert_eq!(found, ["a/near", "a/b/c/deep"]);
        assert!(folder.sample(3).unwrap().is_empty(), "nearest first");
        std::fs::set_permissions(&closed, PermissionsExt::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn what_was_not_finished_is_found() {
        let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = inside.path();
        for folder in ["a/b", "c/d"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for name in ["a/b/one#1", "a/two.json#12", "a/b/whole", "a/b/other#x", "a/b/#1", "beside#1"] {
            std::fs::write(root.join(name), "half").unwrap();
        }
        std::fs::write(outside.path().join("theirs#1"), "theirs").unwrap();
        symlink(outside.path(), root.join("a/away")).unwrap();
        symlink(outside.path().join("theirs#1"), root.join("a/link#1")).unwrap();
        let folder = Folder::open(root, root).unwrap();
        let mut found = folder.unfinished("a").unwrap();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<_> = found.iter().map(|file| (file.name.as_str(), file.size)).collect();
        assert_eq!(names, [("a/b/one", 4), ("a/two.json", 4)]);
        for file in &found {
            folder.remove_unfinished(file).unwrap();
            folder.remove_unfinished(file).unwrap();
        }
        assert!(folder.unfinished("a").unwrap().is_empty());
        assert!(folder.unfinished("nothing").unwrap().is_empty());
        assert!(folder.unfinished("a/away").is_err());
        assert_eq!(folder.unfinished("").unwrap().len(), 1);
        std::fs::write(root.join("c/d/alone#7"), "half").unwrap();
        folder.unfinished("c").unwrap().iter().for_each(|file| folder.remove_unfinished(file).unwrap());
        assert!(!root.join("c").exists());
        assert!(root.join("a/b/whole").exists() && outside.path().join("theirs#1").exists());
    }
}
