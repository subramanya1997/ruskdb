//! Clauses about vectors.

use std::sync::Arc;

use parking_lot::Mutex;
use ruskdb_common::{DenseVector, Error, Problem, Result};
use serde_json::{Value, json};
use tantivy::query::{AllQuery, EmptyQuery, Query};

use super::options::not_yet;
use super::pattern::boosted;
use super::{Building, Occasion, QueryBuilder, Spent, narrowed};
use crate::knn::{
    BestOfEach, ExactClause, Findings, Given, Knn, NearestQuery, Needs, Place, Sought, VectorQuery, refused,
};
use crate::nested::inner::Shown;
use crate::nested::inside::InsideQuery;
use crate::query::{ON_SHARDS, UNMAPPED};
use crate::request::InnerHits;

/// What a builder makes of clauses that have to know about all of an index.
#[derive(Debug, Clone, Default)]
pub(crate) enum Clauses {
    /// Nothing: there is nobody who could find it out first.
    #[default]
    Refused,
    /// What they stand for. The query is looked at, and never run.
    Unasked,
    /// They are only listed, to be looked into before the query is built.
    Listed(Arc<Mutex<Needs>>),
    Known(Arc<Findings>),
}

impl QueryBuilder {
    /// The one for the nested objects of a level that is further in.
    pub(super) fn at(&self, level: usize) -> Option<&Self> {
        self.inside(self.paths.get(level)?).map(|builder| &**builder)
    }

    /// The same, or this one if there is no such level.
    fn at_or_self(&self, level: Option<usize>) -> Option<&Self> {
        level.map_or(Some(self), |level| self.at(level))
    }

    /// Whether the objects of a level are in objects of another.
    fn is_inside(&self, level: usize, around: usize) -> bool {
        let rest = self.paths[level].strip_prefix(&*self.paths[around]);
        rest.is_some_and(|rest| rest.starts_with('.'))
    }

    /// The place of the vectors in a field, if each document is to be found
    /// once.
    pub(crate) fn place_of(&self, field: &str) -> Place {
        Place { level: self.holding(field).level(), ..Place::default() }
    }

    /// The one that knows the vectors at a place.
    pub(crate) fn of_place(&self, place: &Place) -> Option<&Self> {
        self.at_or_self(place.level)
    }

    /// The nested objects that a `knn` section wants to have shown: all that
    /// match and are near enough. Its filters are built with what is known
    /// about `clauses` in them.
    pub(crate) fn shown_by(
        &self,
        knn: &Knn,
        clauses: &Clauses,
        occasion: &Occasion,
    ) -> Result<Option<Shown>> {
        let place = self.place_of(&knn.field);
        let path = place.level.and_then(|level| self.paths.get(level));
        let (Some(asked), Some(level)) = (&knn.inner_hits, path.and_then(|path| self.inside(path))) else {
            return Ok(None);
        };
        let (name, mut request) = InnerHits::of_objects(asked)?;
        request.query = (!knn.filter.is_empty()).then(|| json!({ "bool": { "filter": knn.filter } }));
        let name = name.unwrap_or_else(|| path.map(|path| path.to_string()).unwrap_or_default());
        let occasion = Occasion { nearest: clauses.clone(), ..occasion.clone() };
        let spent = Spent::new(false);
        let root = Building { is_exact: true, ..Building::new(self, &occasion, &spent) };
        let query = boosted(root.at(level, place).compared(knn)?, knn.boost);
        let named = knn.name.iter().map(|name| (name.clone(), query.box_clone())).collect();
        let (level, within) = (level.clone(), Vec::new());
        Ok(Some(Shown { name, around: None, level, query, request, named, within }))
    }

    /// The field of vectors with this name; `None` if nothing is mapped
    /// there.
    fn vectors(&self, name: &str) -> Result<Option<(&Arc<str>, &DenseVector)>> {
        match self.mapper().vector(name) {
            Some(field) => Ok(Some((&field.name, &field.vector))),
            None => match self.field(name) {
                Err(Error::Problem(problem)) if problem.kind == UNMAPPED => Ok(None),
                Err(error) if self.mapper().mapped(name).is_none() => Err(error),
                _ => Err(refused("[knn] queries are only supported on [dense_vector] fields")),
            },
        }
    }

    /// What a `knn` clause or section looks for in this index, if it has
    /// any vectors to look at.
    pub(crate) fn sought(&self, knn: &Knn) -> Result<Option<Sought>> {
        let Some((name, vector)) = self.vectors(&knn.field)? else { return Ok(None) };
        if !vector.indexed {
            return Err(refused(format!(
                "to perform knn search on field [{name}], its mapping must have [index] set to [true]"
            )));
        }
        let Given::Vector(given) = &knn.vector else {
            return Err(not_yet("[query_vector_builder] here"));
        };
        Sought::new(name, vector, given, None, knn.similarity)
    }

    /// Whether a clause compares every vector there is, and finds all of
    /// them.
    fn finds_all(&self, knn: &Knn) -> bool {
        let Some(field) = self.mapper().vector(&knn.field) else { return false };
        let oversample = knn.oversample.or(field.vector.oversample).unwrap_or(0.0);
        field.vector.flat && (oversample == 0.0 || !field.vector.quantized)
    }
}

impl Findings {
    /// How many documents a clause is to find.
    pub(crate) fn wanted(&self, knn: &Knn) -> Result<usize> {
        let wanted = knn.k.unwrap_or_else(|| self.size.min(knn.candidates.unwrap_or(self.size)));
        // Nothing is wanted of a search that only counts, unless it says how
        // much is to be looked at.
        if wanted == 0 && (self.size > 0 || knn.candidates.is_none()) {
            return Err(refused("k must be at least 1, got: 0"));
        }
        Ok(wanted)
    }
}

/// An error in the filter of a clause, told as one in the clause.
pub(crate) fn in_filter(error: Error) -> Error {
    match error {
        Error::Problem(problem) if problem.kind != ON_SHARDS && problem.kind != UNMAPPED => {
            let why = "[knn] failed to parse field [filter]";
            Problem::bad("x_content_parse_exception", why).because(*problem).into()
        }
        other => other,
    }
}

impl<'a> Building<'a> {
    /// The one for the filters of a vector that is looked for at `place`.
    pub(super) fn filtering(&self, place: &Place) -> Result<Self> {
        let index = match place.level {
            level if level == self.root.level() => Some(self.root),
            level => level.and_then(|level| self.root.at(level)),
        };
        let index = index.ok_or_else(|| not_yet("[filter] of vectors in nested objects here"))?;
        let building = self.at(index, place.clone());
        Ok(Self { reaches_out: place.level.is_some(), ..building })
    }

    /// The query for a clause that is about something further out, or that
    /// can only be about something else. `None` if it is to be made as it is.
    ///
    /// Each clause goes by the field it is on, wherever that is around the
    /// vectors. What is in other objects than these is not found.
    pub(super) fn further_out(&self, kind: &str, body: &Value) -> Result<Option<Box<dyn Query>>> {
        let level = match kind {
            // Which it finds depends on what it is run on, if on scores.
            "function_score" | "script_score" if body.get("min_score").is_some() => {
                let inner =
                    body.get("query").and_then(Value::as_object).and_then(|clause| clause.iter().next());
                match inner.map(|(inner, body)| (inner.as_str(), self.field_named(inner, body))) {
                    None | Some(("match_all", _)) => self.root.at_or_self(self.place.around),
                    Some((_, Some(name))) => self.home_of(name),
                    Some(_) => {
                        let what = format!("[{kind}] with [min_score] in the [filter] of vectors in objects");
                        return Err(not_yet(what));
                    }
                }
            }
            "nested" => match body.get("path").and_then(Value::as_str) {
                Some(path) => self.scope_around(path),
                None => return Ok(None),
            },
            "ids" => Some(self.root),
            "script" => self.root.at_or_self(self.place.around),
            _ => match self.field_named(kind, body) {
                Some(name) => self.home_of(name),
                None => return Ok(None),
            },
        };
        let Some(level) = level else { return Ok(Some(Box::new(EmptyQuery))) };
        if level.level() == self.index.level() && kind != "knn" {
            return Ok(None);
        }
        let from = level.level();
        let is_further_out = match self.place.around {
            None => from.is_some(),
            Some(around) => from.is_some_and(|from| self.root.is_inside(from, around)),
        };
        let around = if is_further_out { self.place.around } else { from };
        let place = Place { level: from, around, scopes: self.place.scopes.clone() };
        let outside = self.at(level, place);
        let query = match outside.deeper(|| outside.clause_of(kind, body)) {
            Err(Error::Problem(problem)) if problem.kind == UNMAPPED => Box::new(EmptyQuery),
            result => result?,
        };
        let named = outside.named.into_inner().into_iter();
        self.named.borrow_mut().extend(named.map(|(name, query)| (name, self.joined_in(query, from))));
        Ok(Some(self.joined_in(query, from)))
    }

    /// The one for a field that is further out, where clauses may be on such.
    pub(super) fn reaching(&self, name: &str) -> Option<Self> {
        let home = self.reaches_out.then(|| self.home_of(name)).flatten()?;
        let place = Place { level: home.level(), ..Place::default() };
        (home.level() != self.index.level()).then(|| self.at(home, place))
    }

    /// What knows a field that a clause here may be on.
    pub(super) fn home(&self, name: &str) -> &QueryBuilder {
        self.reaches_out.then(|| self.home_of(name)).flatten().unwrap_or(self.index)
    }

    /// The fields a list stands for, wherever clauses here may look for them.
    pub(super) fn expanded(&self, spec: Option<&Value>) -> Result<Vec<(String, f32)>> {
        let mut fields = self.index.expand_fields(spec)?;
        let own = self.index.level().filter(|_| self.reaches_out);
        let outer = own.into_iter().flat_map(|own| {
            let further_out = (0..own).filter(move |level| self.root.is_inside(own, *level));
            further_out.filter_map(|level| self.root.at(level)).chain([self.root])
        });
        for index in outer {
            for (name, boost) in index.expand_fields(spec)? {
                if fields.iter().all(|(known, _)| *known != name) {
                    fields.push((name, boost));
                }
            }
        }
        Ok(fields)
    }

    /// Leaves out the fields that cannot be searched together with others, as
    /// if they were one field.
    pub(super) fn as_one(&self, fields: &mut Vec<(String, f32)>) {
        let first = fields.first().map(|(name, _)| self.home(name).level());
        if fields.iter().any(|(name, _)| Some(self.home(name).level()) != first) {
            fields.retain(|(name, _)| self.home(name).level() == self.place.around);
        }
    }

    /// The objects this is about in what `query` finds at the level `from`.
    pub(super) fn joined_in(&self, query: Box<dyn Query>, from: Option<usize>) -> Box<dyn Query> {
        match self.index.level() {
            _ if query.is::<EmptyQuery>() => query,
            Some(level) if from != Some(level) => Box::new(InsideQuery { around: query.into(), from, level }),
            _ => query,
        }
    }

    /// The field that a clause is on, if it is on one.
    fn field_named<'v>(&self, kind: &str, body: &'v Value) -> Option<&'v str> {
        const NAMING: &[&str] = &[
            "bitmap_terms",
            "dense_vector",
            "distance_feature",
            "exists",
            "knn",
            "rank_feature",
            "sparse_vector",
        ];
        const SEVERAL: &[&str] = &[
            "bool",
            "boosting",
            "constant_score",
            "dis_max",
            "function_score",
            "match_all",
            "match_none",
            "multi_match",
            "query_string",
            "script_score",
            "simple_query_string",
            "wrapper",
        ];
        if NAMING.contains(&kind) {
            return body.get("field")?.as_str();
        }
        let mut names = body.as_object().filter(|_| !SEVERAL.contains(&kind))?.keys();
        let is_field = |name: &&String| {
            let level = self.root.holding(name);
            level.is_known(name) || level.mapper().mapped(name).is_some()
        };
        names.find(is_field).map(String::as_str)
    }

    /// The level of a field, if the objects this is about are of it or in
    /// objects of it.
    pub(super) fn home_of(&self, name: &str) -> Option<&'a QueryBuilder> {
        let is_computed = self.root.mapper().mapped(name).is_some_and(|field| field.runtime.is_some());
        let level = match name {
            _ if is_computed => return self.root.at_or_self(self.place.around),
            _ if self.root.is_constant(name) => self.root,
            _ if self.root.is_nested(name) => self.root.inside(name).map(|level| &**level)?,
            _ => self.root.holding(name),
        };
        let reaches = match (level.level(), self.index.level()) {
            (None, _) => true,
            (Some(from), Some(own)) => from == own || self.root.is_inside(own, from),
            (Some(_), None) => false,
        };
        reaches.then_some(level)
    }

    /// Where a `nested` clause about `path` starts from: the innermost of the
    /// clauses around that has such objects further in.
    fn scope_around(&self, path: &str) -> Option<&'a QueryBuilder> {
        let scopes = self.place.scopes.iter().rev().filter_map(|scope| self.root.at(*scope));
        scopes.chain([self.root]).find(|scope| scope.inside(path).is_some()).or(Some(self.root))
    }

    pub(super) fn knn(&self, body: &Value) -> Result<Box<dyn Query>> {
        let knn = Knn::clause(body)?;
        if self.spent.is_to_mark {
            let building = self.filtering(&self.place)?;
            knn.filter.iter().try_for_each(|filter| building.clause(filter).map(drop).map_err(in_filter))?;
            self.index.sought(&knn)?;
            self.spent.by_words.set(true);
            return Ok(Box::new(AllQuery));
        }
        if self.spent.is_elsewhere {
            return Ok(Box::new(EmptyQuery));
        }
        let nearest = &self.occasion.nearest;
        let not_here = || not_yet("query [knn] here");
        if let Clauses::Refused = nearest {
            return Err(not_here());
        }
        let all = self.is_exact || matches!(nearest, Clauses::Unasked) || self.index.finds_all(&knn);
        let query: Box<dyn Query> = if all {
            let objects = self.compared(&knn)?;
            match self.place.is_grouped() && !self.is_exact {
                true => Box::new(BestOfEach { objects: objects.into(), place: self.place.clone() }),
                false => objects,
            }
        } else {
            match nearest {
                Clauses::Known(known) => {
                    let nearest = known.nearest(&knn, &self.place).ok_or_else(not_here)?;
                    Box::new(NearestQuery(nearest.clone()))
                }
                Clauses::Listed(listed) => {
                    listed.lock().nearest.push((knn.clone(), self.place.clone()));
                    Box::new(EmptyQuery)
                }
                Clauses::Refused | Clauses::Unasked => Box::new(EmptyQuery),
            }
        };
        self.named_as(&knn.name, boosted(query, knn.boost))
    }

    /// All that have a vector and match the filters, however far away they
    /// are.
    fn compared(&self, knn: &Knn) -> Result<Box<dyn Query>> {
        // A filter may be about the documents, too.
        if self.root.level().is_some() && !knn.filter.is_empty() {
            return Err(not_yet("[filter] of vectors in nested objects here"));
        }
        let building = self.filtering(&self.place)?;
        let filters = knn.filter.iter().map(|filter| building.clause(filter).map_err(in_filter));
        let filters = filters.collect::<Result<Vec<_>>>()?;
        self.named.borrow_mut().append(&mut building.named.into_inner());
        Ok(match self.index.sought(knn)? {
            None => Box::new(EmptyQuery),
            Some(sought) => {
                let all: Box<dyn Query> = Box::new(self.near(sought));
                filters.into_iter().fold(all, narrowed)
            }
        })
    }

    fn near(&self, sought: Sought) -> VectorQuery {
        VectorQuery { sought, mishap: self.occasion.mishap.clone() }
    }

    /// Every document that has a vector, by how similar it is.
    pub(super) fn dense_vector(&self, body: &Value) -> Result<Box<dyn Query>> {
        let ExactClause { field, vector: given, similarity, options } = ExactClause::read(body)?;
        let query: Box<dyn Query> = match self.index.vectors(&field)? {
            None => Box::new(EmptyQuery),
            Some((name, vector)) => {
                // Vectors that are not indexed are not of a similarity.
                let similarity = similarity.or_else(|| (!vector.indexed).then_some(vector.similarity));
                let sought = Sought::new(name, vector, &given, similarity, None)?;
                sought.map_or(Box::new(EmptyQuery) as Box<dyn Query>, |sought| Box::new(self.near(sought)))
            }
        };
        self.finish(&options, query)
    }
}
