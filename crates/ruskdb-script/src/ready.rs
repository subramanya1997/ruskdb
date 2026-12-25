//! Constants the compiler makes ready: regular expressions, and the patterns
//! of `grok` and `dissect`.

use std::sync::Arc;

use crate::dissect::Dissect;
use crate::grok::Grok;
use crate::regexes::{Pattern, PatternObject};
use crate::types::{self, ClassId};
use crate::value::{Object, Value};

#[derive(Debug, Clone)]
pub(crate) enum Ready {
    Pattern(Arc<Pattern>),
    Extractor(Extractor),
}

impl Ready {
    pub fn value(&self) -> Value {
        match self {
            Ready::Pattern(pattern) => Value::obj(PatternObject(pattern.clone())),
            Ready::Extractor(extractor) => Value::obj(extractor.clone()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Extractor {
    Grok(Arc<Grok>),
    Dissect(Arc<Dissect>),
}

impl Object for Extractor {
    fn class(&self) -> ClassId {
        types::GROUP_EXTRACTOR
    }
}
