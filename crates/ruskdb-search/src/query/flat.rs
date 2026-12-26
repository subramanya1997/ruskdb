//! Scores where nobody asked for any.

use tantivy::query::{Occur, Query};

use super::constant::ConstantQuery;
use super::guarded::clauses_of;
use super::scripts::ScriptScoreQuery;
use crate::restrict::Restricted;

/// What scripts are told that every match of `query` scores if scores are not
/// kept. As in Elasticsearch that is one for what scores the same whatever the
/// document, and nothing for words. `None` if it depends on the document.
pub(crate) fn flat_score(query: &dyn Query) -> Option<f32> {
    if let Some(query) = query.downcast_ref::<Restricted>() {
        return flat_score(query.inner());
    }
    if let Some(query) = query.downcast_ref::<ScriptScoreQuery>() {
        return flat_score(query.inner());
    }
    let Some((clauses, _)) = clauses_of(query) else {
        return Some(if has_words(query) { 0.0 } else { 1.0 });
    };
    let counting = clauses.iter().filter(|(occur, clause)| *occur != Occur::MustNot && !is_filter(&**clause));
    let scores: Vec<(Occur, f32)> =
        counting.map(|(occur, clause)| Some((*occur, flat_score(&**clause)?))).collect::<Option<_>>()?;
    let always = |(occur, score): &(Occur, f32)| *occur == Occur::Must || *score == 0.0;
    match &scores[..] {
        // Nothing but filters.
        [] => Some(1.0),
        [(_, only)] => Some(*only),
        several => several.iter().all(always).then(|| several.iter().map(|(_, score)| score).sum()),
    }
}

fn is_filter(query: &dyn Query) -> bool {
    query.downcast_ref::<ConstantQuery>().is_some_and(|constant| constant.score() == 0.0)
}

fn has_words(query: &dyn Query) -> bool {
    let mut has = false;
    if !query.is::<ConstantQuery>() {
        query.query_terms(&mut |_, _| has = true);
    }
    has
}

#[cfg(test)]
mod tests {
    use tantivy::Term;
    use tantivy::query::{AllQuery, BooleanQuery, TermQuery};
    use tantivy::schema::{Field, IndexRecordOption};

    use super::*;

    #[test]
    fn only_what_is_the_same_for_all_documents_scores() {
        let word = || -> Box<dyn Query> {
            let term = Term::from_field_text(Field::from_field_id(0), "a");
            Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
        };
        let all = || -> Box<dyn Query> { Box::new(AllQuery) };
        let filter = || ConstantQuery::boxed(word(), 0.0);
        let several = |clauses| flat_score(&BooleanQuery::new(clauses));
        assert_eq!(flat_score(&*word()), Some(0.0));
        assert_eq!(flat_score(&*all()), Some(1.0));
        assert_eq!(flat_score(&*ConstantQuery::boxed(word(), 3.0)), Some(1.0));
        assert_eq!(several(vec![(Occur::Must, filter())]), Some(1.0));
        assert_eq!(several(vec![(Occur::Must, filter()), (Occur::Must, word())]), Some(0.0));
        assert_eq!(
            several(vec![(Occur::Must, all()), (Occur::Must, all()), (Occur::Should, word())]),
            Some(2.0)
        );
        assert_eq!(several(vec![(Occur::Should, all()), (Occur::Should, word())]), None);
    }
}
