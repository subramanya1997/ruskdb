//! What would come of writing a document, found out without writing it.

use ruskdb_common::{IndexConfig, Result};
use ruskdb_split::{ChosenTemplates, DocMapper, Tally};

use crate::growth::not_added;
use crate::parse;

/// An index as it is, or as it would be, for documents to be tried on.
pub struct Rehearsal {
    config: IndexConfig,
    mapper: DocMapper,
}

impl Rehearsal {
    pub fn new(config: IndexConfig) -> Result<Self> {
        let mapper = DocMapper::new(&config)?;
        Ok(Self { config, mapper })
    }

    /// The fields of a document that would be left out for their values, or
    /// why it would be refused. No document sees the fields that another one
    /// brings.
    pub fn write(&self, id: Option<&str>, raw: &str, chosen: &ChosenTemplates) -> Result<Vec<String>> {
        // Documents of time series have ids of their own.
        let id = id.unwrap_or(if self.mapper.series().is_some() { "" } else { "<n/a>" });
        let value = parse(raw)?;
        let built = self.mapper.build_tracking(id, raw, &value, chosen, &mut Tally::default())?;
        if built.missing.is_empty() {
            return Ok(self.mapper.ignored(&built.doc));
        }
        let mut config = self.config.clone();
        if let Err(why) = config.discover(&built.missing) {
            return Err(not_added(why)?);
        }
        let mapper = DocMapper::new(&config)?;
        Ok(mapper.ignored(&mapper.build(id, raw, &value)?.doc))
    }
}
