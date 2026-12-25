//! Reads out of a query what it looks for in a field.

use std::collections::HashSet;
use std::sync::Arc;

use ruskdb_common::Kind;
use tantivy::Term;
use tantivy::query::{AllQuery, EmptyQuery, Occur, PhraseQuery, Query, TermQuery};
use tantivy::schema::{Field, Type};

use super::{How, Leaf, Levels, Looks, Node, Numbers, On, Placing, Several, Test};
use crate::fuzzy::{Blended, Near, ScoredFuzzyQuery};
use crate::phrase::PrunedPhraseQuery;
use crate::query::NestedQuery;
use crate::query::across::AnyFieldQuery;
use crate::query::combined::OneTextQuery;
use crate::query::compound::DemotingQuery;
use crate::query::constant::ConstantQuery;
use crate::query::covering::CoveringQuery;
use crate::query::functions::FunctionScoreQuery;
use crate::query::guarded::{bool_of, clauses_of};
use crate::query::intervals::Intervals;
use crate::query::kinds::{ColumnPattern, InColumn};
use crate::query::pattern::PatternQuery;
use crate::query::phrases::{Phrase, Place};
use crate::query::positions::{PositionalQuery, Shape, Wanted};
use crate::query::runtime::RuntimeQuery;
use crate::query::same_word::SameWordQuery;
use crate::query::scripts::ScriptScoreQuery;
use crate::query::shingles::{ShingledPhrase, ShingledQuery, ShingledWord};
use crate::query::similarity::FieldQuery;
use crate::query::spans::Spans;
use crate::query::telling::{Bare, BegunQuery, BestOf, Boosted, Named};
use crate::query::typed_shingles::Shingles;
use crate::term::CachedTermQuery;

pub(super) struct Making<'a> {
    on: On<'a>,
    levels: Levels,
    /// The nested objects that the clause at hand is about. `None` for the
    /// documents.
    level: Option<usize>,
    how: How,
    /// Whether scores do not count here.
    filters: bool,
    /// Whether this is about what a function or a script scores.
    is_scored: bool,
    is_included: bool,
    pub numbers: Numbers,
    pub word_weights: Vec<f32>,
    pub leaf_weights: Vec<f32>,
    pub tests: usize,
    /// How many there have been so far.
    pub clauses: u64,
}

impl<'a> Making<'a> {
    pub fn new(on: On<'a>, levels: Levels, how: How, is_included: bool) -> Self {
        Self {
            on,
            levels,
            level: levels.query,
            how,
            filters: false,
            is_scored: false,
            is_included,
            numbers: Numbers::default(),
            word_weights: Vec::new(),
            leaf_weights: Vec::new(),
            tests: 1,
            clauses: 0,
        }
    }

    /// `named` says that the clause is known to be on the field.
    pub fn node(&mut self, query: &dyn Query, named: Option<&Named>, weight: f32, known: bool) -> Node {
        self.clauses += 1;
        if let Some(named) = query.downcast_ref::<Named>() {
            if matches!(self.on, On::Field(field) if *field.name != *named.name) {
                return self.elsewhere(query, known);
            }
            if let Some(words) = &named.words {
                let test = self.test(words);
                return self.leaf(Looks::Word(test), weight);
            }
            return self.node(&*named.inner, Some(named), weight, known);
        }
        if let Some(boosted) = query.downcast_ref::<Boosted>() {
            return self.node(boosted.inner(), named, weight * boosted.boost(), known);
        }
        if let Some(constant) = query.downcast_ref::<ConstantQuery>() {
            // A filter counts nothing for the score, but as a match.
            let score = Some(constant.score()).filter(|score| *score > 0.0).unwrap_or(1.0);
            return self.within(true, |making| making.node(constant.inner(), named, weight * score, known));
        }
        // Shingles are made of words that are marked anyway.
        if let Some(shingled) = query.downcast_ref::<ShingledQuery>() {
            return self.node(shingled.inner(), named, weight, known);
        }
        if let Some(shingled) = query.downcast_ref::<ShingledPhrase>() {
            return self.node(shingled.inner(), named, weight, known);
        }
        if let Some(blended) = query.downcast_ref::<Blended>() {
            return self.node(blended.inner(), named, weight, known);
        }
        if let Some(demoting) = query.downcast_ref::<DemotingQuery>() {
            return self.node(&*demoting.positive, named, weight, known);
        }
        if let Some(scripted) = query.downcast_ref::<ScriptScoreQuery>() {
            return self.scored(|making| making.node(scripted.inner(), named, weight, known));
        }
        if let Some(scored) = query.downcast_ref::<FunctionScoreQuery>() {
            return self.scored(|making| making.node(scored.inner(), named, weight, known));
        }
        if let Some((clauses, least)) = clauses_of(query) {
            let clauses = clauses.iter().map(|(occur, clause)| (*occur, &**clause)).collect();
            return match self.several(clauses, least, false, named, weight, known) {
                Some(node) => node,
                None => self.elsewhere(query, known),
            };
        }
        if let Some(any) = query.downcast_ref::<AnyFieldQuery>() {
            return self.node(&*any.best(&vec![1; any.words().len()]), named, weight, known);
        }
        if let Some(best) = query.downcast_ref::<BestOf>() {
            let clauses = best.each().map(|clause| (Occur::Should, clause)).collect();
            return match self.within(false, |making| making.several(clauses, 1, true, named, weight, known)) {
                Some(node) => node,
                None => self.elsewhere(query, known),
            };
        }
        if let Some(nested) = query.downcast_ref::<NestedQuery>() {
            return self
                .inside(Some(nested.level), |making| making.node(&*nested.objects, None, weight, known));
        }
        if let Some(bare) = query.downcast_ref::<Bare>() {
            return self.inside(bare.level, |making| making.node(&*bare.inner, None, weight, known));
        }
        if let Some(covering) = query.downcast_ref::<CoveringQuery>() {
            // How many it takes is up to the document, but what counts is each.
            let clauses = covering.each().map(|clause| (Occur::Should, clause)).collect();
            return match self.within(false, |making| making.several(clauses, 1, false, named, weight, known))
            {
                Some(node) => node,
                None => self.elsewhere(query, known),
            };
        }
        if let Some(shingles) = query.downcast_ref::<PositionalQuery<Shingles>>().map(PositionalQuery::shape)
        {
            return match self.shingles(shingles, named.is_some(), weight, known) {
                Some(node) => node,
                None => self.elsewhere(query, known),
            };
        }
        if query.is::<AllQuery>() {
            return Node::Always;
        }
        if query.is::<EmptyQuery>() {
            return Node::Never;
        }
        match self.looks(query, named.is_some()).filter(|looks| !self.is_apart(looks)) {
            Some(looks) => self.marked(looks, weight),
            None => self.elsewhere(query, known),
        }
    }

    /// Goes into a clause that a function or a script scores.
    fn scored<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let before = std::mem::replace(&mut self.is_scored, true);
        let out = work(self);
        self.is_scored = before;
        out
    }

    /// What to mark for a clause. If phrases are marked in parts, the words of
    /// one that is scored otherwise count wherever they are, and so does the
    /// begun word of any.
    fn marked(&mut self, looks: Looks, weight: f32) -> Node {
        if self.how != How::Parts {
            return self.leaf(looks, weight);
        }
        let mut alone: Vec<Test> = Vec::new();
        match &looks {
            Looks::Phrase(places, _) if self.is_scored => {
                alone.extend(places.iter().map(|(_, test)| test.clone()));
            }
            Looks::Phrase(places, _) => {
                let last = places.last().map(|(_, test)| test);
                alone.extend(last.filter(|test| is_begun(test) || matches!(test, Test::Like(_))).cloned());
            }
            Looks::Places(placing) if self.is_scored => {
                placing.each_word(false, &mut |words| alone.push(self.test(words)));
            }
            _ => {}
        }
        if alone.is_empty() {
            return self.leaf(looks, weight);
        }
        let mut any = Vec::with_capacity(alone.len() + 1);
        if !self.is_scored {
            any.push(self.leaf(looks, weight));
        }
        any.extend(alone.into_iter().map(|test| self.leaf(Looks::Word(test), weight)));
        Node::Several(Several { any, least: 1, ..Several::default() })
    }

    /// Every run of words that a query for shingles finds.
    fn shingles(&mut self, shingles: &Shingles, named: bool, weight: f32, known: bool) -> Option<Node> {
        if !self.is_on(shingles.field()?, named) {
            return None;
        }
        let (runs, slop) = shingles.runs();
        let mut out = Several { known, least: 1, ..Several::default() };
        for run in runs {
            let looks = match &run[..] {
                [(_, only)] => Looks::Word(self.test(only)),
                _ => {
                    let places = run.into_iter().map(|(at, word)| (at as i64, self.test(word)));
                    Looks::Phrase(places.collect(), i64::from(slop))
                }
            };
            if !self.is_apart(&looks) {
                out.any.push(self.marked(looks, weight));
            }
        }
        match out.any.len() {
            0 => None,
            1 => out.any.pop(),
            _ => Some(Node::Several(out)),
        }
    }

    /// Goes into a clause in which scores do or do not count.
    fn within<T>(&mut self, filters: bool, work: impl FnOnce(&mut Self) -> T) -> T {
        let before = std::mem::replace(&mut self.filters, filters);
        let out = work(self);
        self.filters = before;
        out
    }

    /// Goes into a clause about nested objects.
    fn inside<T>(&mut self, level: Option<usize>, work: impl FnOnce(&mut Self) -> T) -> T {
        let before = std::mem::replace(&mut self.level, level);
        let out = work(self);
        self.level = before;
        out
    }

    /// A clause with nothing to mark, which is only kept if somebody may want
    /// to know whether it matches.
    fn elsewhere(&self, query: &dyn Query, known: bool) -> Node {
        if known || self.how != How::Whole {
            return Node::Always;
        }
        // No document matches what is about the objects in it.
        if self.level != self.levels.query {
            return Node::Never;
        }
        Node::Elsewhere(query.box_clone().into())
    }

    /// What a clause comes to if there is nothing in the field itself. `None`
    /// if that is nothing.
    fn beside(&mut self, clause: &dyn Query, named: Option<&Named>) -> Option<Box<dyn Query>> {
        if let Some(constant) = clause.downcast_ref::<ConstantQuery>() {
            return self.beside(constant.inner(), named);
        }
        if let Some((clauses, least)) = clauses_of(clause) {
            let mut others = Vec::new();
            for (occur, clause) in clauses {
                match self.beside(&**clause, named) {
                    Some(other) => others.push((*occur, other)),
                    None if *occur == Occur::Must => return None,
                    None => {}
                }
            }
            return (!others.is_empty()).then(|| bool_of(others, least));
        }
        let mut trial = Self::new(self.on, self.levels, self.how, self.is_included);
        trial.level = self.level;
        let node = trial.node(clause, named, 1.0, false);
        self.clauses += trial.clauses;
        matches!(node, Node::Elsewhere(_) | Node::Always).then(|| clause.box_clone())
    }

    /// Whether this is about words that were only begun, for which a field
    /// that is searched as one types has a field of its own.
    fn is_apart(&self, looks: &Looks) -> bool {
        let has_own = matches!(self.on, On::Field(field) if field.kind == Kind::SearchAsYouType);
        has_own
            && match looks {
                Looks::Word(test) => is_begun(test),
                // Within a phrase there is no other use for a pattern.
                Looks::Phrase(places, _) => {
                    places.iter().any(|(_, test)| is_begun(test) || matches!(test, Test::Like(_)))
                }
                Looks::Places(_) => false,
            }
    }

    fn leaf(&mut self, looks: Looks, weight: f32) -> Node {
        if let Looks::Word(Test::Is(number)) = &looks {
            self.word_weights[*number as usize] = weight;
        }
        let number = self.leaf_weights.len() as u32;
        self.leaf_weights.push(weight);
        Node::Leaf(Leaf { number, looks })
    }

    /// Clauses that go together, or `None` if there is nothing to mark. Of
    /// some only the best counts, and what each finds is counted `apart`.
    fn several(
        &mut self,
        clauses: Vec<(Occur, &dyn Query)>,
        least: usize,
        apart: bool,
        named: Option<&Named>,
        weight: f32,
        known: bool,
    ) -> Option<Node> {
        let required = clauses.iter().filter(|(occur, _)| *occur == Occur::Must).count();
        let optional = clauses.iter().filter(|(occur, _)| *occur == Occur::Should).count();
        let least = if required == 0 { least.max(1) } else { least };
        let mut out = Several { known, least, apart, ..Several::default() };
        // A filter does not look at what may match or not.
        let is_idle = self.how == How::Whole && self.filters && least == 0;
        for (occur, clause) in clauses {
            match occur {
                Occur::Should if is_idle => {}
                Occur::MustNot if known || self.level != self.levels.query => {}
                Occur::MustNot if self.is_included => {
                    out.not.extend(self.beside(clause, named).map(Arc::from));
                }
                Occur::MustNot => out.not.push(clause.box_clone().into()),
                Occur::Must => match self.node(clause, named, weight, known) {
                    Node::Always => {}
                    Node::Never => return Some(Node::Never),
                    Node::Elsewhere(query) => out.also.push(query),
                    node if node.is_among(&out.all) => {}
                    node => out.all.push(node),
                },
                Occur::Should => match self.node(clause, named, weight, known && least == optional) {
                    Node::Always => out.least = out.least.saturating_sub(1),
                    Node::Never => {}
                    Node::Elsewhere(query) => out.or.push(query),
                    node if least <= 1 && node.is_among(&out.any) => {}
                    node => out.any.push(node),
                },
            }
        }
        if out.all.is_empty() && out.any.is_empty() {
            return None;
        }
        let alone = out.also.is_empty() && out.or.is_empty() && out.not.is_empty();
        if alone && out.all.len() + out.any.len() == 1 && (out.any.is_empty() || out.least <= 1) {
            return out.all.pop().or(out.any.pop());
        }
        out.is_mixed = self.how == How::Whole && out.may_repeat();
        Some(Node::Several(out))
    }

    /// Whether a clause on `field` counts. Its number means another field for
    /// other nested objects.
    fn is_on(&self, field: Field, named: bool) -> bool {
        let is_here = self.level == self.levels.fields;
        match self.on {
            // What is indexed says nothing about a runtime field of the name.
            On::Field(on) => on.runtime.is_none() && (named || is_here && on.field == field),
            On::Any(fields) if is_here => fields.contains(&field),
            On::Any(_) => named,
        }
    }

    /// Whether a word is one of the field.
    fn has(&self, term: &Term, named: bool) -> bool {
        term.value().typ() == Type::Str && self.is_on(term.field(), named)
    }

    /// What a query on one field looks for, if that is the field.
    fn looks(&mut self, query: &dyn Query, named: bool) -> Option<Looks> {
        if let Some(query) = query.downcast_ref::<CachedTermQuery>() {
            return self.word(query.term(), named);
        }
        if let Some(query) = query.downcast_ref::<TermQuery>() {
            return self.word(query.term(), named);
        }
        if let Some(query) = query.downcast_ref::<ScoredFuzzyQuery>() {
            let has = self.has(query.term(), named);
            self.tests += 1;
            return has.then(|| Looks::Word(Test::Near(query.near().clone())));
        }
        if let Some(query) = query.downcast_ref::<BegunQuery>() {
            let has = self.has(query.term(), named);
            self.tests += 1;
            return has.then(|| Looks::Word(Test::Near(Near::prefix(query.term().clone()))));
        }
        if let Some(query) = query.downcast_ref::<PatternQuery>() {
            let has = self.is_on(query.field(), named);
            self.tests += 1;
            return has.then(|| Looks::Word(Test::Like(query.matcher().clone())));
        }
        if let Some(query) = query.downcast_ref::<ColumnPattern>() {
            self.tests += 1;
            return named.then(|| {
                Looks::Word(match &query.sought {
                    InColumn::Like(matcher) => Test::Like(matcher.clone()),
                    InColumn::Near(near) => Test::Near(near.clone()),
                })
            });
        }
        if let Some(query) = query.downcast_ref::<PrunedPhraseQuery>() {
            return self.phrase(query.terms(), 0, named);
        }
        if let Some(query) = query.downcast_ref::<PhraseQuery>() {
            let terms: Vec<(usize, Term)> = query.phrase_terms().into_iter().enumerate().collect();
            return self.phrase(&terms, 0, named);
        }
        if let Some(query) = query.downcast_ref::<FieldQuery>() {
            let whole = query.words.len() - usize::from(query.is_begun);
            let Looks::Phrase(mut places, slop) =
                self.phrase(&query.words[..whole], i64::from(query.slop), named)?
            else {
                return None;
            };
            for (at, begun) in &query.words[whole..] {
                places.push((*at as i64, Test::Near(Near::prefix(begun.clone()))));
                self.tests += 1;
            }
            return Some(Looks::Phrase(places, slop));
        }
        if let Some(shingled) = query.downcast_ref::<ShingledWord>() {
            return self.word(shingled.word(), named);
        }
        if let Some(phrase) = query.downcast_ref::<PositionalQuery<Phrase>>().map(PositionalQuery::shape) {
            let has = self.is_on(phrase.field, named);
            let place = |place: &Place| (i64::from(place.offset), self.test(&place.words));
            let places: Vec<(i64, Test)> = phrase.places.iter().map(place).collect();
            return has.then_some(Looks::Phrase(places, i64::from(phrase.slop)));
        }
        let placing = shape_of::<Intervals>(query).or_else(|| shape_of::<Spans>(query));
        if let Some(placing) = placing {
            // Its words may be of several fields, which only the name tells.
            if !named {
                return None;
            }
            placing.each_word(true, &mut |words| drop(self.test(words)));
            return Some(Looks::Places(placing));
        }
        if let Some(query) = query.downcast_ref::<RuntimeQuery>() {
            if matches!(self.on, On::Field(field) if field.runtime.is_none() || field.name != query.field()) {
                return None;
            }
            return query.wanted().map(|words| Looks::Word(self.test(&words)));
        }
        if let Some(query) = query.downcast_ref::<SameWordQuery>() {
            return self.any_of(query.terms().iter(), named);
        }
        if let Some(query) = query.downcast_ref::<OneTextQuery>() {
            return self.any_of(query.terms(), named);
        }
        let mut terms = Vec::new();
        query.query_terms(&mut |term, _| terms.push(term));
        self.any_of(terms.into_iter(), named)
    }

    fn word(&mut self, term: &Term, named: bool) -> Option<Looks> {
        if !self.has(term, named) {
            return None;
        }
        Some(Looks::Word(Test::Is(self.number(term))))
    }

    fn number(&mut self, term: &Term) -> u32 {
        let value = term.value();
        let number = self.numbers.number(value.as_str().unwrap_or_default());
        self.word_weights.resize(self.numbers.list.len(), 1.0);
        number
    }

    fn any_of<'t>(&mut self, terms: impl Iterator<Item = &'t Term>, named: bool) -> Option<Looks> {
        let terms: Vec<&Term> = terms.filter(|term| self.has(term, named)).collect();
        let numbers: HashSet<u32> = terms.into_iter().map(|term| self.number(term)).collect();
        (!numbers.is_empty()).then_some(Looks::Word(Test::AnyOf(numbers)))
    }

    fn phrase(&mut self, terms: &[(usize, Term)], slop: i64, named: bool) -> Option<Looks> {
        if !self.has(&terms.first()?.1, named) {
            return None;
        }
        let places = terms.iter().map(|(at, term)| (*at as i64, Test::Is(self.number(term))));
        Some(Looks::Phrase(places.collect(), slop))
    }

    fn test(&mut self, words: &Wanted) -> Test {
        if !matches!(words, Wanted::These(_)) {
            self.tests += 1;
        }
        match words {
            Wanted::These(terms) => match &terms[..] {
                [only] => Test::Is(self.number(only)),
                terms => Test::AnyOf(terms.iter().map(|term| self.number(term)).collect()),
            },
            Wanted::Like { matcher, .. } | Wanted::Every { matcher, .. } => Test::Like(matcher.clone()),
            Wanted::Near(near) => Test::Near(near.clone()),
            Wanted::Between { lower, upper, .. } => Test::Between(lower.clone(), upper.clone()),
        }
    }
}

fn shape_of<S: Shape + Placing>(query: &dyn Query) -> Option<Box<dyn Placing>> {
    Some(Box::new(query.downcast_ref::<PositionalQuery<S>>()?.shape().clone()))
}

/// Whether it is about words with a beginning.
fn is_begun(test: &Test) -> bool {
    matches!(test, Test::Near(near) if near.is_prefix())
}
