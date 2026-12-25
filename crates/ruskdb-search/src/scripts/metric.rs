//! The scripts of a scripted metric, which work together.

use std::rc::Rc;
use std::sync::Arc;

use ruskdb_common::Problem;
use ruskdb_script::{Asked, Context, Given, Host, Metric};
use serde_json::Value;
use tantivy::SegmentReader;

use super::computed::Chain;
use super::host::Documents;
use super::{Fields, Inner, Ready};
use crate::query::Occasion;
use crate::query::mishap::Mishap;

fn given(ready: &Ready) -> Given<'_> {
    Given { script: &ready.0.script, params: &ready.0.asked.params }
}

/// The scripts that see documents, ready to be run on those of an index.
pub(crate) struct MetricReady {
    init: Option<Ready>,
    map: Ready,
    combine: Ready,
    /// Those that all of them see.
    params: Value,
}

impl MetricReady {
    /// Compiles the scripts, which may take a moment.
    pub fn new(
        (init, map, combine): (Option<&Asked>, &Asked, &Asked),
        params: &Value,
        fields: &Arc<Fields>,
        occasion: &Occasion,
    ) -> Result<Self, Problem> {
        let ready = |asked: &Asked, context| Ready::new(asked.clone(), context, fields, occasion);
        Ok(Self {
            init: init.map(|init| ready(init, Context::AggsInit)).transpose()?,
            map: ready(map, Context::AggsMap)?,
            combine: ready(combine, Context::AggsCombine)?,
            params: params.clone(),
        })
    }

    pub fn needs_scores(&self) -> bool {
        self.map.script().uses().score
    }

    pub fn mishap(&self) -> &Mishap {
        self.map.mishap()
    }

    /// The scripts on the documents of a segment, all on one thread.
    pub fn on(&self, segment: &SegmentReader) -> Metric {
        let Inner { fields, splits, mishap, .. } = &*self.map.0;
        let (fields, segment, splits) = (fields.clone(), Some(segment.clone()), splits.clone());
        let host = Documents::new(fields, segment, splits, true, mishap.clone(), Chain::default());
        let host: Rc<dyn Host> = Rc::new(host);
        Metric::new(
            self.init.as_ref().map(given),
            given(&self.map),
            given(&self.combine),
            &self.params,
            &host,
            &self.mishap().as_stop(),
        )
    }
}
