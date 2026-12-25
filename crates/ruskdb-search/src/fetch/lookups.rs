//! Runtime fields that show what documents of other indexes have. Here it is
//! only read which documents these are; all hits get theirs together.

use std::sync::Arc;

use ruskdb_common::{Problem, Result, glob, java_text};
use ruskdb_split::{Lookup, SplitNumbers};
use serde_json::{Map, Value};

use super::{Fetcher, Opened};
use crate::leaf::SplitStats;
use crate::nested::inner::rest_of;
use crate::query::Occasion;
use crate::request::{FieldAsked, SearchRequest};
use crate::service::QueryContext;
use crate::top::Candidate;

/// The documents that a field of a hit shows something of: one for each of
/// `values`, if there is any.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sought {
    pub name: String,
    pub lookup: Arc<Lookup>,
    pub values: Vec<String>,
}

pub(super) struct LookupPlan {
    fields: Vec<(String, Arc<Lookup>)>,
    /// Reads what the documents are found by.
    inputs: Box<Fetcher>,
}

impl LookupPlan {
    /// None if there is no such field among those `asked` for, or if the hits
    /// are nested objects, which have none.
    pub fn resolve(
        asked: &[FieldAsked],
        ctx: &Arc<QueryContext>,
        index: &str,
        occasion: &Occasion,
    ) -> Result<Option<Self>> {
        let mapper = ctx.builder.mapper();
        let wanted = |name: &str| asked.iter().any(|asked| glob(&asked.name, name));
        let wanted = mapper.lookups().filter(|(name, _)| wanted(name));
        let fields: Vec<_> = wanted.map(|(name, lookup)| (name.clone(), lookup.clone())).collect();
        if fields.is_empty() || ctx.builder.level().is_some() {
            return Ok(None);
        }
        let mut inputs = Vec::new();
        for (_, lookup) in &fields {
            let input = lookup.input_field.as_str();
            // One lookup has nothing to offer to another one.
            if mapper.lookup(input).is_some() {
                continue;
            }
            let is_known = input.starts_with('_')
                || ctx.builder.holding(input).mapper().holder(input).is_some()
                || mapper.constant(input).is_some()
                || mapper.special(input).is_some();
            if !is_known || input.contains('*') {
                let reason = format!("No field mapping can be found for the field with name [{input}]");
                return Err(Problem::bad("query_shard_exception", reason).into());
            }
            inputs.push(FieldAsked { name: input.into(), format: None, include_unmapped: false });
        }
        let request = SearchRequest { fields: inputs, include_source: false, ..SearchRequest::default() };
        let inputs = Fetcher::new(ctx, index, &request, None, Vec::new(), Vec::new(), occasion)?;
        Ok(Some(Self { fields, inputs: Box::new(inputs) }))
    }

    pub fn needs_numbers(&self) -> bool {
        self.inputs.needs_numbers()
    }

    pub fn read(
        &self,
        split: &SplitStats,
        numbers: Option<&SplitNumbers>,
        candidate: &Candidate,
        opened: &mut Opened,
    ) -> Result<Vec<Sought>> {
        let found = self.inputs.read(split, numbers, candidate, opened)?.fields;
        let sought = self.fields.iter().filter_map(|(name, lookup)| {
            let mut values = Vec::new();
            collect(&found, &lookup.input_field, &mut values);
            let (name, lookup) = (name.clone(), lookup.clone());
            (!values.is_empty()).then_some(Sought { name, lookup, values })
        });
        Ok(sought.collect())
    }
}

/// The values of a field, also those that are shown in nested objects.
fn collect(found: &Map<String, Value>, name: &str, out: &mut Vec<String>) {
    for (key, value) in found {
        let Some(values) = value.as_array() else { continue };
        if key == name {
            out.extend(values.iter().map(java_text));
        } else if let Some(rest) = rest_of(name, key) {
            values.iter().filter_map(Value::as_object).for_each(|object| collect(object, rest, out));
        }
    }
}
