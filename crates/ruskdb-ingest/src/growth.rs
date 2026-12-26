//! Fields that documents bring are added to the mapping of their index.

use std::collections::HashMap;
use std::sync::Arc;

use ruskdb_common::{Error, NewFields, Problem, Result};
use ruskdb_metastore::{Access, Manifest, Metastore};
use ruskdb_split::DocMapper;

use crate::publish::recreated;

/// Times the mapping is made to grow for one batch. Once is enough, unless
/// documents have to be refused for want of room or do not agree.
pub(crate) const MAX_GROWTHS: usize = 20;

/// What came of adding fields.
pub(crate) struct Grown {
    /// The index as it is now, if this has changed it.
    pub manifest: Option<Arc<Manifest>>,
    /// The documents, by their number, whose fields cannot be added.
    pub refused: HashMap<usize, Error>,
}

/// Adds the fields that documents are `missing` to the mapping of an index.
///
/// Those of a document that sees a field otherwise than the mapping does by
/// now, be it for a document before it, are left for another round: it may be
/// refused for that, and then none of its fields is to stay behind. Not so in
/// the `last_rounds`, for a batch of nothing but such documents must not take
/// forever.
pub(crate) async fn grow(
    metastore: &Metastore,
    index: &str,
    uuid: &str,
    missing: &[(usize, NewFields)],
    last_rounds: bool,
) -> Result<Grown> {
    let mut refused = HashMap::new();
    let mut changed = false;
    let committed = metastore.commit(index, |manifest| {
        if manifest.uuid != uuid {
            return Err(recreated(index));
        }
        (refused, changed) = (HashMap::new(), false);
        if let Err(blocked) = manifest.check(Access::ChangeMetadata) {
            refused.extend(missing.iter().map(|(number, _)| (*number, blocked.clone())));
            return Err(Error::Conflict(String::new()));
        }
        let config = &mut manifest.config;
        let before = config.clone();
        let mut added = Vec::new();
        for (number, fields) in missing {
            if !last_rounds && config.mapping.differs(fields) {
                continue;
            }
            match config.discover(fields) {
                Ok(true) => added.push((number, fields)),
                // Those there is no room for are left out in another round.
                Ok(false) | Err(Error::Conflict(_)) => {}
                Err(why) => {
                    refused.insert(*number, not_added(why)?);
                }
            }
        }
        // A mapping that cannot be used must not get there. Dynamic templates
        // can make one.
        if !added.is_empty() && DocMapper::check_grown(config).is_err() {
            *config = before;
            for (number, fields) in std::mem::take(&mut added) {
                let mut with = config.clone();
                match with.discover(fields).and_then(|_| DocMapper::check_grown(&with)) {
                    Ok(()) => {
                        *config = with;
                        added.push((number, fields));
                    }
                    Err(Error::Conflict(_)) => {}
                    // Said of the index as it would be, not of the document.
                    Err(why) if DocMapper::check_series(&with).is_err() => {
                        refused.insert(*number, why);
                    }
                    Err(why) => {
                        refused.insert(*number, not_added(why)?);
                    }
                }
            }
        }
        changed = !added.is_empty();
        // Others may have added all of it already.
        if changed { Ok(()) } else { Err(Error::Conflict(String::new())) }
    });
    let manifest = match committed.await {
        Err(Error::Conflict(_)) if !changed => None,
        committed => Some(committed?),
    };
    if let Some(Manifest { version, config, .. }) = manifest.as_deref() {
        tracing::info!(index, version, fields = config.mapping.num_fields(), "mapping has grown");
    }
    Ok(Grown { manifest, refused })
}

/// The error of a document whose fields cannot be added, if it is about them.
pub(crate) fn not_added(why: Error) -> Result<Error> {
    let why = match why {
        Error::Problem(why) => *why,
        Error::InvalidRequest(why) => Problem::bad("illegal_argument_exception", why),
        other => return Err(other),
    };
    let reason = format!("failed to parse: {}", why.reason);
    Ok(Problem::bad("document_parsing_exception", reason).because(why).into())
}

/// The error of a document whose fields are still missing after so many
/// rounds: without them it would be stored, but not be found by them.
pub(crate) fn never_settled() -> Error {
    Error::Unavailable("the mapping keeps changing: the fields of the document could not be added".into())
}
