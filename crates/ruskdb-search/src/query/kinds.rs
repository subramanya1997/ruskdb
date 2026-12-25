//! What clauses mean on fields that are neither plain words nor single
//! values.

use std::sync::Arc;

use ruskdb_analysis::Piece;
use ruskdb_common::{FieldType, Kind, Part, Result};
use ruskdb_split::MappedField;
use tantivy::query::{BooleanQuery, EmptyQuery, EnableScoring, Occur, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};
use tantivy_common::BitSet;

use super::automaton::Matcher;
use super::constant::{ConstantQuery, no_match};
use super::full_text::Typed;
use super::options::{failed_to_create, not_yet};
use super::pattern::{PatternQuery, Rewrite};
use super::shingles::ShingledPhrase;
use super::steps::side_by_side;
use super::{Building, QueryBuilder};
use crate::knn::refused;
use crate::phrase::PrunedPhraseQuery;

/// Words that may stand where one was only begun, among others whose places
/// count.
const MOST_BEGUN: usize = 4096;

/// The longest beginning that `_index_prefix` has.
const LONGEST_BEGINNING: usize = 20;

/// Words side by side as the one word that a field of shingles has for them.
pub(super) fn shingled<T>(
    words: Vec<(usize, T, String)>,
    size: usize,
    together: impl Fn(&T, &T) -> T,
) -> Vec<(usize, T, String)> {
    let each = words.windows(size).filter(|run| run[0].0 + size - 1 == run[size - 1].0);
    each.map(|run| {
        let text: Vec<&str> = run.iter().map(|(.., text)| text.as_str()).collect();
        (run[0].0, together(&run[0].1, &run[size - 1].1), text.join(" "))
    })
    .collect()
}

/// Whether clauses that name no fields look into this one.
pub(super) fn is_searched_by_default(field: &MappedField) -> bool {
    is_searched_by_pattern(field) && field.field_type != FieldType::Boolean
}

/// Whether a clause that names fields with a pattern looks into this one:
/// what comes with another field says nothing that field does not.
pub(super) fn is_searched_by_pattern(field: &MappedField) -> bool {
    field.part.is_none() && !matches!(field.field_type, FieldType::Binary | FieldType::Point)
}

impl QueryBuilder {
    /// The type of a field as its mapping has it.
    pub(super) fn kind_name(&self, name: &str) -> &'static str {
        let special = || self.mapper.special(name).map(Kind::name);
        let kind = self.mapped(name).map(|mapped| mapped.reading().kind.name());
        kind.or_else(special).unwrap_or("keyword")
    }

    pub(super) fn part(&self, name: &str) -> Option<Part> {
        self.mapper.mapped(name).and_then(|field| field.part)
    }

    /// Of how many words the beginnings of a `search_as_you_type` field are.
    pub(super) fn most_side_by_side(&self, name: &str) -> usize {
        match self.part(&format!("{name}._index_prefix")) {
            Some(Part::Beginnings(most)) => most,
            _ => 1,
        }
    }

    /// Whether matches in the field differ by how often it has a word, how
    /// rare the word is, and how long the field.
    pub(super) fn is_scored(&self, name: &str) -> bool {
        self.mapper.mapped(name).is_none_or(|field| field.kind != Kind::MatchOnlyText)
    }

    /// `query`, whose matches are all the same if the field says so.
    pub(super) fn scored(&self, name: &str, query: Box<dyn Query>) -> Box<dyn Query> {
        if self.is_scored(name) { query } else { self.unweighed(query) }
    }
}

impl Building<'_> {
    /// Refuses a clause on a field that nothing can be looked up in.
    pub(super) fn searchable(&self, name: &str, clause: &str) -> Result<()> {
        let features = self.index.mapper().feature_field(name).map(|field| field.options.kind);
        match (self.index.field(name)?.1, clause) {
            _ if features == Some(Kind::RankFeature) && clause == "term" => {
                Err(refused("Queries on [rank_feature] fields are not supported"))
            }
            _ if features == Some(Kind::RankFeature) || (features.is_some() && clause == "range") => {
                let kind = self.type_name(name);
                Err(refused(format!("Field [{name}] of type [{kind}] does not support {clause} queries")))
            }
            _ if features.is_some() => Ok(()),
            (FieldType::Binary, "term") => Err(failed_to_create("Binary fields do not support searching")),
            (FieldType::Point, "term") => Err(failed_to_create(format!(
                "Geometry fields do not support exact searching, use dedicated geometry queries instead: \
                 [{name}]"
            ))),
            (FieldType::Binary | FieldType::Point, clause) => Err(failed_to_create(format!(
                "Field [{name}] of type [{}] does not support {clause} queries",
                self.type_name(name)
            ))),
            _ => Ok(()),
        }
    }

    /// Refuses a clause that would have to look at several words at once.
    pub(super) fn whole_words(&self, name: &str, clause: &str) -> Result<()> {
        if matches!(clause, "wildcard" | "regexp" | "fuzzy") && self.index.mapper.keyed(name).is_some() {
            return Err(failed_to_create(format!(
                "[{clause}] queries are not currently supported on keyed [flattened] fields."
            )));
        }
        match self.index.part(name) {
            None => Ok(()),
            Some(_) => Err(not_yet(format!("[{clause}] on the field [{name}]"))),
        }
    }

    /// The words of `text`, written as an index would have them in one term,
    /// side by side.
    pub(super) fn exact_part(&self, name: &str, part: Part, text: &str) -> Result<Box<dyn Query>> {
        let words: Vec<&str> = text.split(' ').collect();
        match part {
            Part::Shingles(size) if words.len() == size => {
                let field = self.index.field(name)?.0;
                let terms = words.iter().map(|word| tantivy::Term::from_field_text(field, word));
                Ok(Box::new(PrunedPhraseQuery::new(terms.enumerate().collect())))
            }
            Part::Beginnings(_) if text.chars().count() <= LONGEST_BEGINNING => {
                self.beginning_part(name, part, text)
            }
            _ => Ok(Box::new(EmptyQuery)),
        }
    }

    /// Words that begin with `text`, which may be several words itself.
    pub(super) fn beginning_part(&self, name: &str, part: Part, text: &str) -> Result<Box<dyn Query>> {
        let (Part::Shingles(most) | Part::Beginnings(most)) = part;
        let words: Vec<String> = text.split(' ').map(str::to_string).collect();
        if words.len() > most || text.is_empty() {
            return Ok(Box::new(EmptyQuery));
        }
        self.begun(name, words)
    }

    /// Words side by side, the last of which may go on. How well they fit
    /// does not depend on what it turns out to be.
    pub(super) fn begun(&self, name: &str, mut words: Vec<String>) -> Result<Box<dyn Query>> {
        if words.len() == 1 {
            let word = words.pop().expect("length checked");
            return self.starting_word(name, &word, false, Rewrite::Constant);
        }
        let field = self.index.field(name)?.0;
        let word = |(position, text)| Piece::Word { position, text };
        let pieces = words.into_iter().enumerate().map(word).collect();
        let typed = self.typed(field, pieces, Some(MOST_BEGUN), false)?;
        let place = |step: Typed| step.ways.into_iter().flatten().map(move |(_, words)| (step.at, words));
        let query = self.placed(field, typed.into_iter().flat_map(place).collect(), 0);
        Ok(ConstantQuery::boxed(query, 1.0))
    }

    /// The typed words on a field that has every `size` of them that stand
    /// side by side as one. The last may go on if `prefix_last`.
    pub(super) fn match_shingles(
        &self,
        name: &str,
        steps: &[Vec<Piece>],
        size: usize,
        prefix_last: bool,
        occur: Occur,
    ) -> Result<Box<dyn Query>> {
        let field = self.index.field(name)?.0;
        let complete = if prefix_last { steps.len().saturating_sub(1) } else { steps.len() };
        let mut each = side_by_side(&steps[..complete], field, (size, size), |words| {
            ShingledPhrase::single(words, self.splits())
        });
        if prefix_last && let Some(first) = steps.len().checked_sub(size) {
            let mut words = Vec::with_capacity(size);
            let mut expected = None;
            for step in &steps[first..] {
                if let [Piece::Word { position, text }] = &step[..]
                    && expected.is_none_or(|expected| expected == *position)
                {
                    expected = Some(position + 1);
                    words.push(text.clone());
                }
            }
            if words.len() == size {
                each.push(self.begun(name, words)?);
            }
        }
        Ok(match each.len() {
            0 => Box::new(EmptyQuery),
            _ => Box::new(BooleanQuery::new(each.into_iter().map(|query| (occur, query)).collect())),
        })
    }

    /// Documents with a word that `matcher` accepts, or with such a value if
    /// only the column has them.
    pub(super) fn by_pattern(
        &self,
        name: &str,
        field: Field,
        matcher: Matcher,
        rewrite: Rewrite,
    ) -> Result<Box<dyn Query>> {
        if self.index.is_old() || self.index.in_dictionary(name)? {
            return Ok(PatternQuery::boxed(field, matcher, rewrite, self.splits()));
        }
        // That of a key is in the column with all of them.
        let name = self.index.mapper.keyed(name).map_or(name, |keyed| keyed.field.stored_as.as_str()).into();
        Ok(ConstantQuery::boxed(Box::new(ColumnPattern { name, matcher: matcher.into() }), 1.0))
    }
}

/// Documents with a value in a column of texts that `matcher` accepts.
/// Every document is looked at.
#[derive(Debug, Clone)]
struct ColumnPattern {
    name: String,
    matcher: Arc<Matcher>,
}

impl Query for ColumnPattern {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for ColumnPattern {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut found = BitSet::with_max_value(segment.max_doc());
        if let Some(column) = segment.fast_fields().str(&self.name)? {
            let dictionary = column.dictionary();
            let mut accepted = BitSet::with_max_value(dictionary.num_terms() as u32);
            let mut stream = dictionary.search(&*self.matcher).into_stream()?;
            while stream.advance() {
                accepted.insert(stream.term_ord() as u32);
            }
            if accepted.len() > 0 {
                for doc in 0..segment.max_doc() {
                    if column.term_ords(doc).any(|ord| accepted.contains(ord as u32)) {
                        found.insert(doc);
                    }
                }
            }
        }
        let found = tantivy::query::BitSetDocSet::from(found);
        Ok(Box::new(tantivy::query::ConstScorer::new(found, boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<tantivy::query::Explanation> {
        let mut scorer = self.scorer(segment, 1.0)?;
        let at = if scorer.doc() < doc { scorer.seek(doc) } else { scorer.doc() };
        match at == doc && at != TERMINATED {
            true => Ok(tantivy::query::Explanation::new("a value that fits the pattern", 1.0)),
            false => Err(no_match(doc)),
        }
    }
}
