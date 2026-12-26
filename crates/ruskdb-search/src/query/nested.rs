//! `nested`: clauses about each of the objects in a document.

use ruskdb_common::{Error, Problem, Result};
use serde_json::Value;
use tantivy::query::{EmptyQuery, Query};

use super::Building;
use super::options::{Options, illegal, unfit};
use crate::knn::{Place, asks_nearest};
use crate::nested::inner::Shown;
use crate::nested::query::{Mode, NestedQuery};
use crate::request::InnerHits;

/// The error for two that want to show objects under the same name.
pub(crate) fn shown_twice(name: &str) -> Error {
    let why = format!("[inner_hits] already contains an entry for key [{name}]");
    super::options::on_shard(Problem::bad("illegal_argument_exception", why))
}

impl Building<'_> {
    pub(super) fn nested(&self, body: &Value) -> Result<Box<dyn Query>> {
        let options = Options::body("nested", body)?;
        options.only(&["query", "path", "score_mode", "ignore_unmapped", "inner_hits"])?;
        let mode = match options.text("score_mode")? {
            Some(name) => Mode::parse(&name)
                .ok_or_else(|| illegal(format!("No score mode for child query [{name}] found")))?,
            None => Mode::Avg,
        };
        let ignores_unmapped = options.flag("ignore_unmapped", false)?;
        let clause = options.get("query").ok_or_else(|| illegal("[nested] requires 'query' field"))?;
        let path = options.text("path")?.ok_or_else(|| illegal("[nested] requires 'path' field"))?;
        let asked = options.get("inner_hits").map(InnerHits::of_objects).transpose()?;

        let Some(level) = self.index.inside(&path) else {
            // Objects are in others, and not the other way round.
            if ignores_unmapped || self.index.is_nested(&path) {
                return self.finish(&options, Box::new(EmptyQuery));
            }
            return Err(unfit(format!("[nested] failed to find nested object under path [{path}]")));
        };
        self.spent.by_words.set(self.spent.by_words.get() || self.spent.is_to_mark);
        let mut scopes = self.place.scopes.clone();
        scopes.extend(level.level());
        let place = Place { level: level.level(), around: self.index.level(), scopes };
        let within = self.at(level, place.clone());
        let together = within.splits().clone();
        let objects = within.clause(clause)?;
        let mut inside = within.done(objects);
        let objects = inside.query.box_clone();
        if asked.is_some() && !self.is_exact && asks_nearest(clause) {
            // All objects are shown that are near enough, and not only the
            // nearest one of each hit.
            let exact = Building { is_exact: true, ..self.at(level, place) };
            let all = exact.clause(clause)?;
            inside = exact.done(all);
        }
        if let Some((name, mut request)) = asked {
            let name = name.unwrap_or(path);
            let mut shown = self.shown.borrow_mut();
            if shown.iter().any(|known| known.name == name) {
                return Err(shown_twice(&name));
            }
            request.query = Some(clause.clone());
            let query = inside.query.box_clone();
            let around = self.index.level();
            let (named, within) = (inside.named, inside.shown);
            shown.push(Shown { name, around, level: level.clone(), query, request, named, within });
        }
        let query = NestedQuery {
            objects: objects.into(),
            mode,
            around: self.index.level(),
            level: level.level().unwrap_or_default(),
            schema: level.mapper().schema().clone(),
            together,
        };
        self.spent.nested.borrow_mut().push(query.clone());
        self.finish(&options, Box::new(query))
    }
}
