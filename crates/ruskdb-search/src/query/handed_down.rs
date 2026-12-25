//! Boosts of queries that are made of others.
//!
//! Whoever scores hands a boost down to the last clause, and for most of them
//! an explanation can as well multiply what comes out in the end. Not where a
//! function or a script has made something of the score: what it adds is not
//! boosted, and a least score is one of the score with its boost.

use tantivy::Score;
use tantivy::query::{Occur, Query};

use super::compound::DemotingQuery;
use super::functions::FunctionScoreQuery;
use super::guarded::{bool_of, clauses_of};
use super::pattern::boosted;
use super::scripts::ScriptScoreQuery;
use super::telling::{BestOf, Boosted};
use crate::nested::query::NestedQuery;

/// `query` with `boost` where it counts, if there is such a clause in it.
pub(super) fn handed_down(query: &dyn Query, boost: Score) -> Option<Box<dyn Query>> {
    if query.is::<FunctionScoreQuery>() || query.is::<ScriptScoreQuery>() {
        return Some(boosted(query.box_clone(), boost));
    }
    let one = |query: &dyn Query| handed_down(query, boost);
    if let Some((clauses, needed)) = clauses_of(query) {
        let (counting, others): (Vec<_>, Vec<_>) =
            clauses.iter().partition(|(occur, _)| *occur != Occur::MustNot);
        let boosted = to_each(counting.iter().map(|(_, clause)| &**clause), boost)?;
        let counting = counting.iter().map(|(occur, _)| *occur).zip(boosted);
        let others = others.iter().map(|(occur, clause)| (*occur, clause.box_clone()));
        Some(bool_of(counting.chain(others).collect(), needed))
    } else if let Some(query) = query.downcast_ref::<BestOf>() {
        Some(BestOf::boxed(to_each(query.each(), boost)?, query.share()))
    } else if let Some(query) = query.downcast_ref::<Boosted>() {
        handed_down(query.inner(), boost * query.boost())
    } else if let Some(query) = query.downcast_ref::<DemotingQuery>() {
        Some(Box::new(DemotingQuery { positive: one(&*query.positive)?.into(), ..query.clone() }))
    } else if let Some(query) = query.downcast_ref::<NestedQuery>() {
        Some(Box::new(NestedQuery { objects: one(&*query.objects)?.into(), ..query.clone() }))
    } else {
        None
    }
}

/// All of these with the boost, if it matters to one where it goes.
fn to_each<'a>(each: impl Iterator<Item = &'a dyn Query>, boost: Score) -> Option<Vec<Box<dyn Query>>> {
    let each: Vec<_> = each.map(|query| handed_down(query, boost).ok_or(query)).collect();
    let boosted = |one: Result<_, &dyn Query>| one.unwrap_or_else(|query| boosted(query.box_clone(), boost));
    each.iter().any(Result::is_ok).then(|| each.into_iter().map(boosted).collect())
}
