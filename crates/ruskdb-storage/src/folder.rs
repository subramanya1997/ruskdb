//! A folder that others may write to as well.

use std::collections::HashSet;
use std::path::{Path as FilePath, PathBuf};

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
}

impl std::fmt::Display for Folder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Folder({})", self.root.display())
    }
}

fn refused(why: String) -> Error {
    Error::Generic { store: "folder", source: why.into() }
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
    /// The folder has to be there.
    pub(crate) fn open(root: &FilePath) -> Result<Self> {
        let root = root.canonicalize().map_err(|e| refused(format!("{}: {e}", root.display())))?;
        let files = LocalFileSystem::new_with_prefix(&root)?.with_automatic_cleanup(true);
        Ok(Self { files, root })
    }

    /// Refuses a file that a link leads to, or that is one. Folders that are
    /// `known` not to be links are not looked at again.
    fn check(&self, path: &Path, known: &mut HashSet<PathBuf>) -> Result<()> {
        let mut at = self.root.clone();
        for part in path.as_ref().split('/').filter(|part| !part.is_empty()) {
            at.push(part);
            if known.contains(&at) {
                continue;
            }
            if is_link(&at)? {
                return Err(refused(format!("{} is a link, and links are not followed here", at.display())));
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
        let folder = Folder::open(inside.path()).unwrap();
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
}
