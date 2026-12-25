//! `nested`: clauses about each of the objects in a document.

use ruskdb_common::{Problem, Result};
use serde_json::Value;
use tantivy::query::{EmptyQuery, Query};

use super::Building;
use super::options::{Options, illegal, unfit};
use crate::nested::inner::Shown;
use crate::nested::query::{Mode, NestedQuery};
use crate::request::InnerHits;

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
        let inside = Building::new(level, self.occasion, self.spent);
        let together = inside.splits().clone();
        let objects = inside.clause(clause)?;
        let inside = inside.done(objects);
        if let Some((name, mut request)) = asked {
            let name = name.unwrap_or(path);
            let mut shown = self.shown.borrow_mut();
            if shown.iter().any(|known| known.name == name) {
                let why = format!("[inner_hits] already contains an entry for key [{name}]");
                return Err(super::options::on_shard(Problem::bad("illegal_argument_exception", why)));
            }
            request.query = Some(clause.clone());
            let query = inside.query.box_clone();
            let around = self.index.level();
            let (named, within) = (inside.named, inside.shown);
            shown.push(Shown { name, around, level: level.clone(), query, request, named, within });
        }
        let query = NestedQuery {
            objects: inside.query.into(),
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
