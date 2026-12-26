//! `inner_hits` of `nested`: which of the objects in a hit matched.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_split::DocNumbers;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tantivy::query::{EnableScoring, Query, Weight};
use tantivy::{DocAddress, DocId, SegmentOrdinal};

use super::levels::{OpenLevel, Way};
use super::wide;
use crate::fetch::{Fetcher, Opened};
use crate::leaf::{SplitStats, err};
use crate::query::two_steps::{TwoSteps, steps_of};
use crate::query::{Occasion, QueryBuilder};
use crate::ranking::Ranking;
use crate::request::{MAX_INNER_HITS, SearchRequest};
use crate::rescore::Scoring;
use crate::response::{Hit, InnerResult};
use crate::restrict::{Ranges, Restricted};
use crate::service::QueryContext;
use crate::together::Together;
use crate::top::{Candidate, Wanted, top};

/// Objects that the hits of a split may show together.
const MAX_SHOWN: usize = 100_000;

/// What a clause about nested objects wants to have shown of them.
pub(crate) struct Shown {
    pub name: String,
    /// The number of the level around the objects. `None` for documents.
    pub around: Option<usize>,
    pub level: Arc<QueryBuilder>,
    pub query: Box<dyn Query>,
    pub request: SearchRequest,
    /// The clauses in `query` that have a name, and those that want to have
    /// something shown of the objects in these.
    pub named: Vec<(String, Box<dyn Query>)>,
    pub within: Vec<Shown>,
}

/// The same with all that depends on the index worked out.
pub(crate) struct Section {
    name: String,
    around: Option<usize>,
    level: usize,
    query: Box<dyn Query>,
    ranking: Ranking,
    from: usize,
    size: usize,
    fetcher: Fetcher,
    /// These objects in all splits.
    together: Arc<Together>,
}

impl Section {
    pub fn new(root: &Arc<QueryContext>, index: &str, shown: Shown, occasion: &Occasion) -> Result<Self> {
        let Shown { name, around, level, query, request, named, within } = shown;
        let limit = root.number_setting("max_inner_result_window", MAX_INNER_HITS as u64);
        request.check_inner_window(Some(&name), limit)?;
        let number = level.level().unwrap_or_default();
        let explain = request.explain.then(|| Scoring { query: query.box_clone(), passes: Arc::default() });
        let ranking = Ranking::resolve(&request.sort, None, request.track_scores, &level, occasion, 0)?;
        let (from, size) = (request.from, request.size);
        let fetcher = Fetcher::of_objects(root, number, index, &request, explain, named, within, occasion)?;
        let together = level.among(occasion);
        Ok(Self { name, around, level: number, query, ranking, from, size, fetcher, together })
    }

    /// Whether scores are shown, of these objects or of some in them. They are
    /// even where the clause has no say in the score of the document.
    pub fn is_scored(&self) -> bool {
        let shown = self.size > 0 && (self.ranking.scores() || self.fetcher.explains());
        shown || self.fetcher.scores_objects()
    }

    pub fn needs_numbers(&self) -> bool {
        self.fetcher.needs_numbers()
    }

    /// Whether the text of a vector is needed to show these.
    pub fn takes_vector(&self, name: &str) -> bool {
        self.fetcher.takes_any(name)
    }

    /// The path of the outermost objects that are needed to show these.
    pub fn outermost<'a>(&self, root: &'a QueryContext) -> &'a str {
        let levels = root.builder.mapper().levels();
        let mut level = &levels[self.level];
        while let Some(above) = level.above {
            level = &levels[above];
        }
        &level.path
    }

    /// Fills in what there is of the objects in hits. These are of one split,
    /// in the order it has them, each with what there is of its source.
    pub fn fill(
        &self,
        split: &SplitStats,
        hits: &mut [(&Candidate, &mut Hit)],
        sources: &[Source],
        pool: &rayon::ThreadPool,
    ) -> Result<()> {
        let mut found = Vec::with_capacity(hits.len());
        if let Some(levels) = split.levels()
            && let Some(level) = levels.level(self.level)?
        {
            let stats = level.stats.within(&self.together);
            let mut finder = Finder::new(self, level, &stats, pool)?;
            let mut open: Option<(SegmentOrdinal, Option<Way>)> = None;
            for (at, (Candidate { doc, .. }, _)) in hits.iter().enumerate() {
                if open.as_ref().is_none_or(|(segment, _)| *segment != doc.segment_ord) {
                    let segment = split.searcher().segment_reader(doc.segment_ord).segment_id();
                    let way = levels.way(self.around, self.level, segment)?;
                    open = Some((doc.segment_ord, way));
                }
                let Some((_, Some(way))) = &open else { continue };
                let result = finder.find(way, doc.doc_id)?;
                found.push((at, way.clone(), result));
            }
            self.show(&stats, hits, sources, &mut found, pool)?;
        }
        for (_, hit) in hits.iter_mut() {
            hit.inner.push((self.name.clone(), InnerResult::default()));
        }
        for (at, _, Found { total, max_score, objects }) in found {
            let hits_of = objects.into_iter().map(|(_, hit)| hit).collect();
            if let Some((_, result)) = hits[at].1.inner.last_mut() {
                *result = InnerResult { total, total_as_int: false, max_score, hits: hits_of };
            }
        }
        Ok(())
    }

    /// Loads what is wanted of the objects that were found.
    fn show(
        &self,
        stats: &SplitStats,
        hits: &[(&Candidate, &mut Hit)],
        sources: &[Source],
        found: &mut [(usize, Way, Found)],
        pool: &rayon::ThreadPool,
    ) -> Result<()> {
        let count: usize = found.iter().map(|(_, _, found)| found.objects.len()).sum();
        if count > MAX_SHOWN {
            let why = format!("[inner_hits] would return [{count}] objects, which is more than is allowed");
            return Err(Problem::bad("illegal_argument_exception", why).into());
        }
        let mut opened = Opened::default();
        let mut inner = Vec::new();
        for (at, way, found) in found.iter_mut() {
            let around: &Hit = hits[*at].1;
            for (candidate, hit) in &mut found.objects {
                let place = self.place(around, way.offsets(candidate.doc.doc_id));
                *hit = Hit {
                    index: around.index.clone(),
                    id: around.id.clone(),
                    nested: place,
                    score: candidate.score,
                    sort: self.shown_keys(candidate),
                    ..Hit::default()
                };
                let source = &sources[*at];
                let object = source.at(&hit.nested);
                self.fetcher.load_object(stats, candidate, source, object.as_ref(), &mut opened, hit)?;
                inner.push((&*candidate, hit, source.clone()));
            }
        }
        if self.fetcher.accounts() {
            inner.sort_by_key(|(candidate, ..)| candidate.doc);
            let sources: Vec<Source> = inner.iter().map(|(_, _, source)| source.clone()).collect();
            let mut inner: Vec<_> = inner.into_iter().map(|(candidate, hit, _)| (candidate, hit)).collect();
            self.fetcher.account_for(stats, &mut inner, &sources, pool)?;
        }
        Ok(())
    }

    fn shown_keys(&self, candidate: &Candidate) -> Vec<Value> {
        self.ranking.keys.iter().zip(&candidate.keys).map(|(key, value)| key.show(value)).collect()
    }

    /// Where an object is, given its places in what is around it. Those of
    /// levels that the clause passed over are named after these.
    fn place(&self, around: &Hit, offsets: Vec<DocId>) -> Vec<(String, u32)> {
        let mut place = around.nested.clone();
        let steps = &self.fetcher.steps()[self.fetcher.steps().len() - offsets.len()..];
        place.extend(steps.iter().cloned().zip(offsets));
        place
    }
}

/// The objects in one hit that matched: how many, and the best ones.
#[derive(Default)]
struct Found {
    total: u64,
    max_score: Option<f32>,
    objects: Vec<(Candidate, Hit)>,
}

/// Looks for objects in one hit after the other, only ever further on.
struct Finder<'a> {
    section: &'a Section,
    level: &'a OpenLevel,
    stats: &'a SplitStats,
    pool: &'a rayon::ThreadPool,
    weight: Box<dyn Weight>,
    open: Option<(SegmentOrdinal, Box<dyn TwoSteps>)>,
}

impl<'a> Finder<'a> {
    fn new(
        section: &'a Section,
        level: &'a OpenLevel,
        stats: &'a SplitStats,
        pool: &'a rayon::ThreadPool,
    ) -> Result<Self> {
        let scoring = EnableScoring::enabled_from_statistics_provider(stats, stats.searcher());
        let weight = section.query.weight(scoring).map_err(err)?;
        Ok(Self { section, level, stats, pool, weight, open: None })
    }

    fn find(&mut self, way: &Way, parent: DocId) -> Result<Found> {
        let range = way.objects(parent);
        let Section { from, size, ranking, query, .. } = self.section;
        if range.is_empty() {
            return Ok(Found::default());
        }
        let depth = if *size == 0 { 0 } else { from + size };
        if !ranking.keys.is_empty() && depth > 0 {
            let segment = self.level.segment(way).segment_id();
            let query = Restricted::to_docs(query.box_clone(), Ranges::from_iter([(segment, range)]));
            let wanted = Wanted { ranking, collapse: None, k: depth, base: 0 };
            let found = top(self.stats, &query, &wanted, self.pool, true)?;
            let objects = found.hits.into_iter().skip(*from).map(|hit| (hit, Hit::default())).collect();
            let total = found.matched.unwrap_or_default();
            return Ok(Found { total, max_score: found.max_score, objects });
        }
        if self.open.as_ref().is_none_or(|(segment, _)| *segment != way.segment) {
            let scorer = self.weight.scorer(self.level.segment(way), 1.0).map_err(err)?;
            self.open = Some((way.segment, steps_of(scorer)));
        }
        let Some((_, matches)) = &mut self.open else { return Ok(Found::default()) };
        let (mut total, mut best) = (0, Vec::new());
        let mut next = matches.first_within(range.clone());
        while let Some(object) = next {
            total += 1;
            if depth > 0 {
                best.push((matches.score(), object));
            }
            next = matches.first_within(object + 1..range.end);
        }
        best.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let max_score = best.first().map(|(score, _)| *score);
        let objects = best.into_iter().skip(*from).take(*size).map(|(score, doc)| {
            let doc = DocAddress::new(way.segment, doc);
            let (keys, group, rescored) = Default::default();
            (Candidate { keys, score: Some(score), doc, group, rescored }, Hit::default())
        });
        Ok(Found { total, max_score, objects: objects.collect() })
    }
}

/// What nested objects have from the document around them.
#[derive(Clone, Default)]
pub(crate) struct Source {
    /// What there is of its source. `None` if it is not kept, or if nobody
    /// needs it.
    fields: Option<Arc<Map<String, Value>>>,
    /// Whether integers that are too large for JSON values are hidden in it.
    hides: bool,
    /// Its version and sequence number, if they are wanted.
    pub numbers: Option<DocNumbers>,
}

impl Source {
    /// Only what holds the objects at these paths is read.
    pub fn read(raw: &str, paths: &[&str]) -> Result<Self> {
        let hidden = wide::hide(raw);
        let raw = hidden.as_deref().unwrap_or(raw);
        let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw).map_err(Error::internal)?;
        let mut kept = Map::new();
        for (key, value) in fields {
            if paths.iter().any(|path| rest_of(path, &key).is_some() || rest_of(&key, path).is_some()) {
                kept.insert(key, serde_json::from_str(value.get()).map_err(Error::internal)?);
            }
        }
        Ok(Self { fields: Some(Arc::new(kept)), hides: hidden.is_some(), numbers: None })
    }

    /// Something that is made of its fields, as text.
    pub fn text(&self, value: &Value) -> String {
        let text = value.to_string();
        if self.hides { wide::put_back(&text) } else { text }
    }

    pub fn with(self, numbers: Option<DocNumbers>) -> Self {
        Self { numbers, ..self }
    }

    pub fn is_known(&self) -> bool {
        self.fields.is_some()
    }

    /// The object at a place, given from the outside in.
    pub fn at(&self, place: &[(String, u32)]) -> Option<Map<String, Value>> {
        let fields = self.fields.as_deref()?;
        let ((path, offset), further) = place.split_first()?;
        let mut object = nth_object(fields, path, *offset)?;
        for (path, offset) in further {
            object = nth_object(&object, path, *offset)?;
        }
        Some(object)
    }
}

/// What is left of `path` within `outer`: nothing if they are the same.
pub(crate) fn rest_of<'a>(path: &'a str, outer: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(outer)?;
    if rest.is_empty() { Some(rest) } else { rest.strip_prefix('.') }
}

/// One of the objects at `path`, by its number among them.
fn nth_object(fields: &Map<String, Value>, path: &str, number: u32) -> Option<Map<String, Value>> {
    let (mut left, mut found) = (number, None);
    let _ = each_object(fields, path, &mut |object| {
        if left == 0 {
            found = Some(object.into_owned());
            return ControlFlow::Break(());
        }
        left -= 1;
        ControlFlow::Continue(())
    });
    found
}

/// Goes through the objects that indexing makes of what is at `path`, until
/// `with` has seen enough.
pub(crate) fn each_object<'v, Name: AsRef<str>>(
    fields: impl IntoIterator<Item = (Name, &'v Value)>,
    path: &str,
    with: &mut dyn FnMut(Cow<'v, Map<String, Value>>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    fn within<'v>(
        value: &'v Value,
        path: &str,
        with: &mut dyn FnMut(Cow<'v, Map<String, Value>>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        match value {
            Value::Array(items) => items.iter().try_for_each(|item| within(item, path, with)),
            Value::Object(object) if path.is_empty() => with(Cow::Borrowed(object)),
            Value::Object(object) => each_object(object, path, with),
            _ => ControlFlow::Continue(()),
        }
    }
    fields.into_iter().try_for_each(|(key, value)| {
        let key = key.as_ref();
        // Dots at the end mean nothing, unless they are in the name.
        let key = if key == path { key } else { key.trim_end_matches('.') };
        if let Some(rest) = rest_of(path, key) {
            return within(value, rest, with);
        }
        // `a.b` where `a` is what has the objects.
        match rest_of(key, path) {
            Some(rest) => with(Cow::Owned(Map::from_iter([(rest.to_string(), value.clone())]))),
            None => ControlFlow::Continue(()),
        }
    })
}

/// The object alone in a document, at the place where it was.
pub(crate) fn wrapped(path: &str, object: &Map<String, Value>) -> Value {
    let object = Value::Object(object.clone());
    path.rsplit('.').fold(object, |inner, name| Value::Object(Map::from_iter([(name.to_string(), inner)])))
}

/// The other way round: what is at a path in the text of a document made so.
pub(crate) fn inside(path: &str, document: &str) -> Result<Box<RawValue>> {
    let mut at = document;
    for name in path.split('.') {
        let fields: BTreeMap<String, &RawValue> = serde_json::from_str(at).map_err(Error::internal)?;
        at = fields.get(name).map_or("{}", |value| value.get());
    }
    RawValue::from_string(at.to_owned()).map_err(Error::internal)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn objects_are_found_where_indexing_found_them() {
        let raw = json!({
            "a": [{ "k": 1 }, null, [{ "k": 2 }, { "b.c": [{ "m": 1 }, { "m": 2 }] }], {}],
            "a.k": 5,
            "o": [{ "a": { "x": 1 } }, { "a": [{ "x": 2 }] }, { "a.x": 3 }],
            "p.": [{ "x.": 1 }, { "x": 2 }],
            "p.y.": 3,
            "other": "long",
        });
        let source = Source::read(&raw.to_string(), &["a", "o.a", "p"]).unwrap();
        let at = |place: &[(&str, u32)]| {
            let place: Vec<_> = place.iter().map(|(path, at)| (path.to_string(), *at)).collect();
            source.at(&place).map(Value::Object)
        };
        assert_eq!(at(&[("a", 0)]), Some(json!({ "k": 1 })));
        assert_eq!(at(&[("a", 1)]), Some(json!({ "k": 2 })));
        assert_eq!(at(&[("a", 2), ("b.c", 1)]), Some(json!({ "m": 2 })));
        assert_eq!(at(&[("a", 3)]), Some(json!({})));
        assert_eq!(at(&[("a", 4)]), Some(json!({ "k": 5 })));
        assert_eq!(at(&[("a", 5)]), None);
        assert_eq!(at(&[("o.a", 1)]), Some(json!({ "x": 2 })));
        assert_eq!(at(&[("o.a", 2)]), Some(json!({ "x": 3 })));
        assert_eq!(at(&[("p", 1)]), Some(json!({ "x": 2 })));
        assert_eq!(at(&[("p", 2)]), Some(json!({ "y": 3 })));
        assert_eq!(at(&[("other", 0)]), None);
        let document = wrapped("o.a", &Map::from_iter([("x".to_string(), json!(1))]));
        assert_eq!(document, json!({ "o": { "a": { "x": 1 } } }));
        assert_eq!(inside("o.a", &document.to_string()).unwrap().get(), r#"{"x":1}"#);
        assert_eq!(inside("o.b", &document.to_string()).unwrap().get(), "{}");
    }
}
