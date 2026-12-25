//! One text looked for in several fields that together count as one text.

use std::sync::Arc;

use ruskdb_analysis::Piece;
use ruskdb_common::{Error, FieldType, Problem, Result};
use serde_json::Value;
use tantivy::fieldnorm::FieldNormReader;
use tantivy::query::{BooleanQuery, EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED, TantivyError, Term};

use super::constant::no_match;
use super::full_text::{Matching, all_if_empty};
use super::options::{Options, conjunction, failed_to_create, illegal, not_yet, token};
use super::positions::Wanted;
use super::same_word::AnyOf;
use super::similarity::{FieldStats, Similarity, idf};
use super::steps::{steps, written_out};
use super::telling::BestOf;
use super::{Building, boosted};
use crate::term::{CachedTermQuery, postings};

/// A typed word, and those that stand for it, in fields that are one text. It
/// is there as often as in all of them together, and that text is as long as
/// they are, where a field counts as if it were there as often as its weight
/// says.
#[derive(Debug, Clone)]
pub(crate) struct OneTextQuery {
    fields: Arc<[WeightedField]>,
}

#[derive(Debug)]
struct WeightedField {
    part: TextPart,
    words: Vec<Term>,
}

/// A field that is a part of the text.
#[derive(Debug, Clone, Copy)]
struct TextPart {
    field: Field,
    weight: Score,
    /// Whether it matters how often a word is there.
    counts: bool,
}

impl OneTextQuery {
    fn boxed(parts: &[TextPart], words: &[&str]) -> Box<dyn Query> {
        let of = |field| words.iter().map(|word| Term::from_field_text(field, word)).collect();
        let fields = parts.iter().map(|&part| WeightedField { part, words: of(part.field) });
        Box::new(Self { fields: fields.collect() })
    }

    /// The fields and what each counts.
    pub fn fields(&self) -> impl Iterator<Item = (Field, Score)> + '_ {
        self.fields.iter().map(|field| (field.part.field, field.part.weight))
    }

    /// The words, which are the same ones in each field.
    pub fn words(&self) -> &[Term] {
        self.fields.first().map_or(&[], |field| &field.words)
    }

    pub fn terms(&self) -> impl Iterator<Item = &Term> {
        self.fields.iter().flat_map(|field| &field.words)
    }
}

impl Query for OneTextQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = scoring else {
            let word = |term: &Term| CachedTermQuery::boxed(term.clone(), IndexRecordOption::Basic);
            let any = self.terms().map(|term| (Occur::Should, word(term)));
            return BooleanQuery::new(any.collect()).weight(scoring);
        };
        let (mut docs, mut held, mut tokens) = (0, 0, 0);
        let (mut some_with_lengths, mut some_without) = (false, false);
        for WeightedField { part: TextPart { field, weight, .. }, words } in &*self.fields {
            let stats = FieldStats::new(searcher, statistics_provider, *field)?;
            if stats.docs() == 0 {
                continue;
            }
            let has_lengths = searcher.schema().get_field_entry(*field).has_fieldnorms();
            some_with_lengths |= has_lengths;
            some_without |= !has_lengths;
            docs = docs.max(stats.docs());
            // Whole ones after each field, as in Lucene.
            tokens = (tokens as f64 + f64::from(*weight) * stats.tokens() as f64) as u64;
            for word in words {
                held = held.max(tantivy::query::Bm25StatisticsProvider::doc_freq(&stats, word)?);
            }
        }
        if some_with_lengths && some_without {
            return Err(TantivyError::InvalidArgument(
                "[combined_fields] requires norms to be consistent across fields: some fields have norms \
                 enabled, while others have norms disabled"
                    .into(),
            ));
        }
        let average = tokens.max(1) as Score / docs.max(1) as Score;
        let similarity = Similarity::new(idf(held, docs), average);
        Ok(Box::new(OneTextWeight {
            fields: self.fields.clone(),
            has_lengths: some_with_lengths,
            similarity,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.terms().for_each(|term| visitor(term, false));
    }
}

struct OneTextWeight {
    fields: Arc<[WeightedField]>,
    has_lengths: bool,
    similarity: Similarity,
}

impl OneTextWeight {
    fn open(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<OneTextScorer> {
        let mut each = Vec::with_capacity(self.fields.len());
        for WeightedField { part, words } in &*self.fields {
            let mut any = Vec::with_capacity(words.len());
            for word in words {
                any.extend(postings(segment, word, IndexRecordOption::WithFreqs)?);
            }
            // Its length counts also where none of the words is in it.
            let lengths = segment.fieldnorms_readers().get_field(part.field)?;
            each.push(Found { any: AnyOf::new(any), lengths, part: *part });
        }
        let mut scorer = OneTextScorer {
            each,
            doc: 0,
            has_lengths: self.has_lengths,
            similarity: self.similarity.clone(),
            boost,
        };
        scorer.settle();
        Ok(scorer)
    }
}

impl Weight for OneTextWeight {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let scorer = self.open(segment, boost)?;
        Ok(if scorer.doc == TERMINATED { Box::new(EmptyScorer) } else { Box::new(scorer) })
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.open(segment, 1.0)?;
        if scorer.doc > doc || scorer.seek(doc) != doc {
            return Err(no_match(doc));
        }
        Ok(self.similarity.explain(scorer.length(), scorer.frequency()))
    }
}

/// The words in one field of a segment.
struct Found {
    any: AnyOf,
    lengths: Option<FieldNormReader>,
    part: TextPart,
}

struct OneTextScorer {
    each: Vec<Found>,
    doc: DocId,
    has_lengths: bool,
    similarity: Similarity,
    boost: Score,
}

impl OneTextScorer {
    fn settle(&mut self) -> DocId {
        self.doc = self.each.iter().map(|found| found.any.doc()).min().unwrap_or(TERMINATED);
        self.doc
    }

    fn frequency(&self) -> Score {
        let here = self.each.iter().filter(|found| found.any.doc() == self.doc);
        let times = |found: &Found| if found.part.counts { found.any.frequency() } else { 1 };
        here.map(|found| found.part.weight * times(found) as Score).sum()
    }

    /// The code of the length of all fields together.
    fn length(&self) -> u8 {
        if !self.has_lengths {
            return FieldNormReader::fieldnorm_to_id(1);
        }
        let length =
            |found: &Found| Some(found.part.weight * found.lengths.as_ref()?.fieldnorm(self.doc) as Score);
        let length: Score = self.each.iter().filter_map(length).sum();
        FieldNormReader::fieldnorm_to_id(length.round() as u32)
    }
}

impl DocSet for OneTextScorer {
    fn advance(&mut self) -> DocId {
        self.seek(self.doc.saturating_add(1))
    }

    fn seek(&mut self, target: DocId) -> DocId {
        for found in &mut self.each {
            found.any.seek_to(target);
        }
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.each.iter().fold(0, |sum, found| sum.saturating_add(found.any.size()))
    }
}

impl Scorer for OneTextScorer {
    fn score(&mut self) -> Score {
        self.boost * self.similarity.score(self.length(), self.frequency())
    }
}

const OPTIONS: &[&str] = &[
    "query",
    "fields",
    "operator",
    "minimum_should_match",
    "zero_terms_query",
    "auto_generate_synonyms_phrase_query",
];

fn unparsed(option: &str, why: impl Into<String>) -> Error {
    let reason = format!("[combined_fields] failed to parse field [{option}]");
    let cause = Problem::bad("illegal_argument_exception", why);
    Problem::bad("x_content_parse_exception", reason).because(cause).into()
}

impl Building<'_> {
    pub(super) fn combined_fields(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("combined_fields", body)?;
        options.only(OPTIONS)?;
        let Some(text) = body.get("query") else { return Err(illegal("Required [query]")) };
        let text = match text {
            Value::String(text) => text,
            other => {
                let why = format!("[combined_fields] query doesn't support values of type: {}", token(other));
                return Err(Problem::bad("x_content_parse_exception", why).into());
            }
        };
        let matching = Matching {
            all_if_empty: all_if_empty(&options)?,
            minimum: options.get("minimum_should_match"),
            synonyms_as_phrases: options.flag("auto_generate_synonyms_phrase_query", true)?,
            ..Matching::plain(conjunction(&options, "operator")?, None)
        };
        let asked = options.get("fields").filter(|fields| !fields.as_array().is_some_and(Vec::is_empty));
        if asked.is_none() {
            return Err(failed_to_create("In [combined_fields] query, at least one field must be provided"));
        }
        let named = self.index.expand_fields(asked)?;
        if named.iter().any(|(_, weight)| *weight < 1.0) {
            return Err(unparsed("fields", "[combined_fields] requires field boosts to be >= 1.0"));
        }
        let mut fields = Vec::with_capacity(named.len());
        for (name, weight) in &named {
            let (field, field_type) = self.index.field(name)?;
            if field_type != FieldType::Text || self.index.part(name).is_some() {
                let kind = self.type_name(name);
                let why =
                    format!("Field [{name}] of type [{kind}] does not support [combined_fields] queries");
                return Err(failed_to_create(why));
            }
            self.searchable(name, "combined_fields")?;
            let mapper = &self.index.mapper;
            if mapper.index_expansion(name).is_some() || mapper.search_expansion(name).is_some() {
                let why = "whose analyzer ends in shingles or the beginnings of words";
                return Err(not_yet(format!("[combined_fields] on the field [{name}], {why},")));
            }
            fields.push(TextPart { field, weight: *weight, counts: self.index.is_scored(name) });
        }
        let Some(((first, _), others)) = named.split_first() else {
            return self.finish(&options, Box::new(tantivy::query::EmptyQuery));
        };
        let searched_as = |name: &str| self.index.mapper.searched_as(name);
        if others.iter().any(|(name, _)| searched_as(name) != searched_as(first)) {
            let why = "All fields in [combined_fields] query must have the same search analyzer";
            return Err(failed_to_create(why));
        }
        let steps = written_out(steps(self.pieces_of(first, text, None)?), false);
        self.count(steps.len() * fields.len())?;
        let each = steps.iter().map(|step| self.in_one_text(step, &named, &fields, &matching));
        let query = self.together(each.collect::<Result<_>>()?, &matching)?;
        self.finish(&options, query)
    }

    /// What was typed at one place. A document counts by the best way to say
    /// it that it has.
    fn in_one_text(
        &self,
        step: &[Piece],
        named: &[(String, f32)],
        fields: &[TextPart],
        matching: &Matching<'_>,
    ) -> Result<Box<dyn Query>> {
        let (mut words, mut phrases) = (Vec::new(), Vec::new());
        for piece in step {
            match piece {
                Piece::Word { text, .. } => words.push(text.as_str()),
                Piece::Any { alternatives, .. } => {
                    for way in alternatives {
                        match &way[..] {
                            [(_, only)] => words.push(only),
                            several => phrases.push(several),
                        }
                    }
                }
            }
        }
        words.sort_unstable();
        words.dedup();
        self.count(fields.len() * (words.len() + phrases.iter().map(|way| way.len()).sum::<usize>()))?;
        let one_text = |words: &[&str]| -> Box<dyn Query> {
            if !self.spent.is_to_mark {
                return OneTextQuery::boxed(fields, words);
            }
            // Those who mark words want to know which field they are in.
            let each = named.iter().zip(fields).map(|((name, _), field)| {
                self.on(name, || None, OneTextQuery::boxed(std::slice::from_ref(field), words))
            });
            BestOf::boxed(each.collect(), 0.0)
        };
        let mut ways: Vec<Box<dyn Query>> = Vec::with_capacity(1 + phrases.len());
        if !words.is_empty() {
            ways.push(one_text(&words));
        }
        for way in phrases {
            ways.push(match matching.synonyms_as_phrases {
                true => {
                    let each = named.iter().zip(fields).map(|((name, weight), TextPart { field, .. })| {
                        let word = |word: &str| Wanted::These(vec![Term::from_field_text(*field, word)]);
                        let words = way.iter().map(|(at, text)| (*at, word(text))).collect();
                        let phrase = self.placed(*field, words, 0);
                        (Occur::Should, boosted(self.on(name, || None, phrase), *weight))
                    });
                    Box::new(BooleanQuery::new(each.collect()))
                }
                false => {
                    let each = way.iter().map(|(_, word)| (Occur::Must, one_text(&[word])));
                    Box::new(BooleanQuery::new(each.collect()))
                }
            });
        }
        Ok(match ways.len() {
            1 => ways.remove(0),
            _ => BestOf::boxed(ways, 0.0),
        })
    }
}
