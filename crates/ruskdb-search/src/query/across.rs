//! One text looked for in several fields as if they were one.

use std::cmp::Reverse;
use std::sync::Arc;

use ruskdb_common::{Error, Result};
use serde_json::Value;
use tantivy::query::{EmptyQuery, EnableScoring, Query, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{Score, Term};

use super::Building;
use super::constant::everything_scored;
use super::full_text::Matching;
use super::guarded::union;
use super::pattern::boosted;
use super::same_word::SameWordQuery;
use super::similarity::FieldStats;
use super::telling::BestOf;
use crate::fuzzy::Blended;
use crate::term::CachedTermQuery;

/// A typed word in any of several fields, or another that stands for it. A
/// document counts by the best it has. All are about as common as the most
/// common one, so that a word does not count for more in a field where nobody
/// would look for it.
#[derive(Debug, Clone)]
pub(crate) struct AnyFieldQuery {
    words: Arc<[(Term, Score)]>,
    share: Score,
}

impl AnyFieldQuery {
    fn boxed(words: Vec<(Term, Score)>, share: Score) -> Box<dyn Query> {
        Box::new(Self { words: words.into(), share })
    }

    /// The best of the words, each as common as `held` says.
    pub fn best(&self, held: &[u64]) -> Box<dyn Query> {
        let each = self.words.iter().zip(held).filter(|(_, held)| **held > 0);
        let each = each.map(|((term, boost), held)| {
            let word = CachedTermQuery::boxed(term.clone(), IndexRecordOption::WithFreqs);
            boosted(Blended::boxed(term.field(), word, *held), *boost)
        });
        BestOf::boxed(each.collect(), self.share)
    }

    pub fn words(&self) -> &[(Term, Score)] {
        &self.words
    }
}

impl Query for AnyFieldQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, statistics_provider } = scoring else {
            return self.best(&vec![1; self.words.len()]).weight(scoring);
        };
        let mut most = statistics_provider.total_num_docs()?;
        let mut held = Vec::with_capacity(self.words.len());
        for (term, _) in &*self.words {
            let documents = statistics_provider.doc_freq(term)?;
            if documents > 0 {
                most = most.min(FieldStats::new(searcher, statistics_provider, term.field())?.tokens());
            }
            held.push(documents);
        }
        match held.iter().all(|documents| *documents == 0) {
            true => EmptyQuery.weight(scoring),
            false => self.best(&alike(&held, most)).weight(scoring),
        }
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.words.iter().for_each(|(term, _)| visitor(term, false));
    }
}

/// How many documents each of some words counts as being in, no more than
/// `most`: as many as the most common one, and one more for each that is in
/// fewer than the one before it.
fn alike(held: &[u64], most: u64) -> Vec<u64> {
    let mut order: Vec<usize> = (0..held.len()).filter(|n| held[*n] > 0).collect();
    order.sort_by_key(|n| Reverse(held[*n]));
    let mut out = vec![0; held.len()];
    let mut before = order.first().map_or(0, |n| held[*n]);
    let mut counts = before.min(most);
    for n in order {
        counts += u64::from(held[n] < before);
        out[n] = counts.min(most);
        before = held[n];
    }
    out
}

/// Fields that are taken as one, with what finds each typed word in them.
struct Group<'a> {
    /// By the name of what queries on them are analyzed by.
    searched_as: &'a str,
    fields: Vec<InField<'a>>,
}

struct InField<'a> {
    name: &'a str,
    boost: f32,
    each: Vec<Box<dyn Query>>,
}

impl Building<'_> {
    /// Every word in any of the fields. Those with different analyzers have
    /// different words, so only fields with the same one are taken as one.
    /// The others are looked at one after the other. None if the text has no
    /// words in any of them.
    pub(super) fn across(
        &self,
        fields: &[(String, f32)],
        value: &Value,
        matching: &Matching<'_>,
        share: f32,
    ) -> Result<Option<Box<dyn Query>>> {
        let mut groups: Vec<Group<'_>> = Vec::new();
        for (name, boost) in fields {
            let each: Vec<Box<dyn Query>> = match self.found_in(name, value, matching) {
                Ok(found) => found.each.into_iter().map(|query| self.of_documents(name, query)).collect(),
                Err(Error::Problem(_)) if matching.lenient => continue,
                Err(why) => return Err(why),
            };
            let searched_as = match matching.analyzer {
                Some(_) => "",
                None => self.index.mapper.searched_as(name),
            };
            let words = each.len();
            let field = InField { name, boost: *boost, each };
            let same = |group: &&mut Group<'_>| {
                group.searched_as == searched_as && group.fields[0].each.len() == words
            };
            match groups.iter_mut().find(same) {
                Some(group) => group.fields.push(field),
                None => groups.push(Group { searched_as, fields: vec![field] }),
            }
        }
        if !groups.is_empty() && groups.iter().all(|group| group.fields[0].each.is_empty()) {
            return Ok(None);
        }
        let several = groups.len() > 1;
        let mut queries = Vec::with_capacity(groups.len());
        for Group { mut fields, .. } in groups {
            let words = fields[0].each.len();
            let mut each = Vec::with_capacity(words);
            for _ in 0..words {
                let word =
                    fields.iter_mut().filter_map(|field| Some((field.name, field.boost, field.each.pop()?)));
                each.push(self.in_any(word.collect(), share));
            }
            each.reverse();
            let query = self.together(each, matching)?;
            queries.push(if several { everything_scored(query) } else { query });
        }
        queries.retain(|query| !query.is::<EmptyQuery>());
        Ok(Some(match queries.len() {
            0 | 1 => union(queries),
            _ => BestOf::boxed(queries, share),
        }))
    }

    /// One typed word in each of some fields.
    fn in_any(&self, fields: Vec<(&str, f32, Box<dyn Query>)>, share: f32) -> Box<dyn Query> {
        if self.spent.is_to_mark || fields.len() == 1 {
            let each =
                fields.into_iter().map(|(name, boost, query)| boosted(self.on(name, || None, query), boost));
            let mut each: Vec<_> = each.collect();
            return if each.len() == 1 { each.remove(0) } else { BestOf::boxed(each, share) };
        }
        let (mut words, mut others) = (Vec::new(), Vec::new());
        let mut sort = |query: &dyn Query, boost: f32| {
            if let Some(word) = query.downcast_ref::<CachedTermQuery>() {
                words.push((word.term().clone(), boost));
            } else if let Some(same) = query.downcast_ref::<SameWordQuery>() {
                words.extend(same.terms().iter().map(|term| (term.clone(), boost)));
            } else if !query.is::<EmptyQuery>() {
                others.push(boosted(query.box_clone(), boost));
            }
        };
        for (_, boost, query) in &fields {
            match query.downcast_ref::<BestOf>() {
                // A word and several words that say the same.
                Some(ways) => ways.each().for_each(|way| sort(way, *boost)),
                None => sort(&**query, *boost),
            }
        }
        if words.is_empty() && others.is_empty() {
            return Box::new(EmptyQuery);
        }
        if !words.is_empty() {
            others.insert(0, AnyFieldQuery::boxed(words, share));
        }
        if others.len() == 1 { others.remove(0) } else { BestOf::boxed(others, share) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_about_as_common_as_the_most_common_one() {
        assert_eq!(alike(&[3, 40, 0, 3, 7], 100), [42, 40, 0, 42, 41]);
        assert_eq!(alike(&[5, 5], 100), [5, 5]);
        assert_eq!(alike(&[9, 12], 10), [10, 10]);
        assert_eq!(alike(&[0, 0], 10), [0, 0]);
    }
}
