//! Which objects belong to which document, or to which object of the level
//! around theirs.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use tantivy::DocId;
use tantivy::columnar::ColumnValues;
use tantivy::columnar::column_values::{
    ALL_U64_CODEC_TYPES, load_u64_based_column_values, serialize_u64_based_column_values,
};
use tantivy::directory::{Directory, ManagedDirectory, OwnedBytes};

use crate::{index_err, read_error};

const MAGIC: &[u8; 4] = b"RSP1";

/// The file with the links of a segment of objects.
pub(crate) fn path_of(segment: &str) -> PathBuf {
    PathBuf::from(format!("{segment}.parents"))
}

/// The links of one segment of objects. Parents are the documents of the
/// segment around it. Both numbers only rise, which they are stored by: a few
/// bits for each.
#[derive(Clone)]
pub struct Links {
    /// For each parent its first object, or that of the next one that has
    /// any. After the last parent, the number of objects.
    firsts: Arc<dyn ColumnValues<u64>>,
    parents: Arc<dyn ColumnValues<u64>>,
}

impl Links {
    pub fn num_parents(&self) -> DocId {
        self.firsts.num_vals().saturating_sub(1)
    }

    pub fn num_objects(&self) -> DocId {
        self.parents.num_vals()
    }

    #[inline]
    pub fn parent(&self, object: DocId) -> DocId {
        self.parents.get_val(object) as DocId
    }

    /// The parents of `objects`.
    pub fn parents(&self, objects: &[DocId], out: &mut [u64]) {
        self.parents.get_vals(objects, out);
    }

    /// The first object of `parent` or of one after it, or the number of
    /// objects if there is none.
    #[inline]
    pub fn first(&self, parent: DocId) -> DocId {
        match parent < self.firsts.num_vals() {
            true => self.firsts.get_val(parent) as DocId,
            false => self.num_objects(),
        }
    }

    pub fn objects(&self, parent: DocId) -> Range<DocId> {
        self.first(parent)..self.first(parent.saturating_add(1))
    }

    /// Opens those of a segment. Call from a blocking thread.
    pub(crate) fn open(directory: &dyn Directory, segment: &str) -> Result<Self> {
        let bytes = directory.open_read(&path_of(segment)).map_err(read_error)?;
        Self::parse(segment, bytes.read_bytes().map_err(read_error)?)
    }

    /// The same where a file is thought to have what tantivy puts at the end
    /// of its own.
    pub(crate) fn load(directory: &ManagedDirectory, segment: &str) -> Result<Self> {
        let bytes = directory.atomic_read(&path_of(segment)).map_err(read_error)?;
        Self::parse(segment, OwnedBytes::new(bytes))
    }

    fn parse(segment: &str, mut bytes: OwnedBytes) -> Result<Self> {
        let corrupt = || Error::Index(format!("corrupt links of the nested objects in segment {segment}"));
        if bytes.len() < 12 || &bytes[..4] != MAGIC {
            return Err(corrupt());
        }
        let length = u64::from_le_bytes(bytes[4..12].try_into().map_err(|_| corrupt())?);
        bytes.advance(12);
        let length =
            usize::try_from(length).ok().filter(|length| *length < bytes.len()).ok_or_else(corrupt)?;
        let (firsts, parents) = bytes.split(length);
        if firsts.is_empty() {
            return Err(corrupt());
        }
        let links = Self {
            firsts: load_u64_based_column_values(firsts).map_err(index_err)?,
            parents: load_u64_based_column_values(parents).map_err(index_err)?,
        };
        let ends = links.firsts.num_vals().checked_sub(1).map(|last| links.firsts.get_val(last));
        match ends == Some(u64::from(links.num_objects())) {
            true => Ok(links),
            false => Err(corrupt()),
        }
    }

    /// Writes those of `segment`, whose objects have these `parents`.
    pub(crate) fn write(
        directory: &dyn Directory,
        segment: &str,
        parents: &[u64],
        num_parents: DocId,
    ) -> Result<()> {
        let mut firsts = Vec::with_capacity(num_parents as usize + 1);
        for (object, parent) in parents.iter().enumerate() {
            while firsts.len() as u64 <= *parent {
                firsts.push(object as u64);
            }
        }
        if firsts.len() > num_parents as usize {
            return Err(Error::Internal("nested objects of a document that is not there".into()));
        }
        firsts.resize(num_parents as usize + 1, parents.len() as u64);
        let column = |values: &[u64]| {
            let mut out = Vec::new();
            serialize_u64_based_column_values(&values, &ALL_U64_CODEC_TYPES, &mut out).map(|()| out)
        };
        let (firsts, parents) = (column(&firsts).map_err(index_err)?, column(parents).map_err(index_err)?);
        let mut out = MAGIC.to_vec();
        out.extend((firsts.len() as u64).to_le_bytes());
        out.extend(firsts);
        out.extend(parents);
        directory.atomic_write(Path::new(&path_of(segment)), &out).map_err(index_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScratchDirectory;

    #[test]
    fn the_objects_of_a_parent_are_a_range() {
        let folder = tempfile::tempdir().unwrap();
        let files = ScratchDirectory::open(folder.path()).unwrap();
        let many: Vec<u64> = (0..5000).flat_map(|parent| (0..parent % 4).map(move |_| parent)).collect();
        for (parents, num_parents) in
            [(vec![0], 1), (vec![2, 2, 5], 9), (vec![0, 1, 2], 3), (vec![7], 8), (many, 5000)]
        {
            Links::write(&files, "a", &parents, num_parents).unwrap();
            let links = Links::open(&files, "a").unwrap();
            assert_eq!((links.num_parents(), links.num_objects()), (num_parents, parents.len() as u32));
            for parent in 0..num_parents + 2 {
                let expected: Vec<u32> = (0..parents.len() as u32)
                    .filter(|object| parents[*object as usize] == u64::from(parent))
                    .collect();
                assert_eq!(links.objects(parent).collect::<Vec<_>>(), expected, "{parent}");
            }
            for (object, parent) in parents.iter().enumerate() {
                assert_eq!(u64::from(links.parent(object as u32)), *parent);
            }
        }
        assert!(Links::write(&files, "a", &[3], 3).is_err());
        for damaged in [&b""[..], b"RSP1", b"RSP1\x01\0\0\0\0\0\0\0", b"RSP1\0\0\0\0\0\0\0\0\x01"] {
            files.atomic_write(&path_of("b"), damaged).unwrap();
            assert!(Links::open(&files, "b").is_err());
        }
    }
}
