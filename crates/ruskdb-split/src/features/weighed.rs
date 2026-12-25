//! Reading the weights of tokens, a block at a time.

use ruskdb_common::Result;
use tantivy::directory::{CompositeFile, FileSlice};
use tantivy::index::SegmentComponent;
use tantivy::positions::PositionReader;
use tantivy::postings::{BlockSegmentPostings, TermInfo};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, SegmentReader};

use super::decode;
use crate::{index_err, read_error};

/// Documents in a block of tantivy's.
const BLOCK: usize = 128;

/// Where the weights of a field are in a segment.
pub struct WeightsFile(FileSlice);

impl WeightsFile {
    /// `None` if no document of the segment has the field.
    pub fn open(segment: &SegmentReader, field: Field) -> Result<Option<Self>> {
        let file = segment.open_read(SegmentComponent::Positions).map_err(index_err)?;
        let fields = CompositeFile::open(&file).map_err(read_error)?;
        Ok(fields.open_read(field).map(Self))
    }
}

/// The documents of a segment that have a token, with its weight in each.
///
/// A token is in a document once, so the block of weights that belongs to a
/// block of documents has the same number.
pub struct Weighed {
    postings: BlockSegmentPostings,
    weights: PositionReader,
    /// Those of the block, once somebody has asked for them.
    codes: [u32; BLOCK],
    decoded: [f32; BLOCK],
    are_read: bool,
}

impl Weighed {
    /// `token` is where the token is in the dictionary of the field.
    pub fn open(segment: &SegmentReader, field: Field, file: &WeightsFile, token: &TermInfo) -> Result<Self> {
        let index = segment.inverted_index(field).map_err(read_error)?;
        let postings = index.read_block_postings_from_terminfo(token, IndexRecordOption::Basic);
        let weights = file.0.slice(token.positions_range.clone()).read_bytes().map_err(read_error)?;
        Ok(Self {
            postings: postings.map_err(read_error)?,
            weights: PositionReader::open(weights).map_err(read_error)?,
            codes: [0; BLOCK],
            decoded: [0.0; BLOCK],
            are_read: false,
        })
    }

    /// The documents of the block it is at; none after the last one.
    pub fn docs(&self) -> &[DocId] {
        self.postings.docs()
    }

    /// The documents of the block and the weights they have.
    pub fn block(&mut self) -> (&[DocId], &[f32]) {
        let len = self.postings.docs().len();
        if !self.are_read && len > 0 {
            // The number of the first document of the block, which does not
            // move anything.
            let first = self.postings.rank(self.postings.docs()[0]);
            self.weights.read(u64::from(first), &mut self.codes[..len]);
            for (weight, code) in self.decoded.iter_mut().zip(&self.codes) {
                *weight = decode(*code);
            }
            self.are_read = true;
        }
        (self.postings.docs(), &self.decoded[..len])
    }

    /// Goes on to the next block.
    pub fn advance(&mut self) {
        self.postings.advance();
        self.are_read = false;
    }

    /// Goes on to the block that has the first document from `target` on, and
    /// returns its place there. If there is none, that is where the last
    /// block ends.
    pub fn seek(&mut self, target: DocId) -> usize {
        let docs = self.postings.docs();
        if docs.last().is_none_or(|last| *last < target) {
            self.are_read = false;
            self.postings.seek(target);
        }
        self.postings.docs().partition_point(|doc| *doc < target)
    }
}
