//! Fields that documents bring are added to the mapping of their index.
//!
//! The mapping is to grow as if the operations of a request had been carried
//! out one after the other, and nothing that is refused may add to it. All of
//! them are read with the mapping there is, though. So whatever might have come
//! out otherwise after those before it is read again once their fields are
//! there.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ruskdb_common::{Error, IndexConfig, Mapping, NewFields, Problem, Result};
use ruskdb_metastore::{Access, Manifest, Metastore};
use ruskdb_split::DocMapper;

use crate::publish::recreated;

/// Times the mapping is made to grow for one batch. Once is enough, unless
/// documents have to be refused for want of room or do not agree.
pub(crate) const MAX_GROWTHS: usize = 20;

/// Ways to see the same fields that are told apart. If there are more, all
/// that is left waits.
const MAX_VIEWS: usize = 8;

/// What an operation comes to that has to do with fields the mapping lacked.
pub(crate) struct Brought {
    /// The document, or the chain of operations on one. Within a chain each
    /// builds on those before it.
    pub by: usize,
    pub what: What,
}

pub(crate) enum What {
    Fields(NewFields),
    /// It was refused for what it has at this path. If those before it bring a
    /// field of that name, or leave no room for one, it may be taken.
    Refused(String, Error),
}

impl What {
    pub fn is_fields(&self) -> bool {
        matches!(self, Self::Fields(_))
    }
}

/// What came of adding fields.
pub(crate) struct Grown {
    /// The index as it is now, if this has changed it.
    pub manifest: Option<Arc<Manifest>>,
    /// Which operations are refused for what they brought, by its number.
    pub refused: HashMap<usize, Error>,
}

/// Adds the fields that were `brought` to the mapping of an index, in this
/// order. What has to wait for others is left for another round.
///
/// Nothing waits in the `last_rounds`: a batch of nothing but documents that
/// do not agree must not take forever. Those that are refused after all may
/// leave fields then.
pub(crate) async fn grow(
    metastore: &Metastore,
    index: &str,
    uuid: &str,
    brought: &[Brought],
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
            let fields = brought.iter().enumerate().filter(|(_, brought)| brought.what.is_fields());
            refused.extend(fields.map(|(number, _)| (number, blocked.clone())));
            return Err(Error::Conflict(String::new()));
        }
        let config = &mut manifest.config;
        let before = config.clone();
        (refused, changed) = settle(config, brought, last_rounds, false)?;
        // A mapping that cannot be used must not get there. Dynamic templates
        // can make one.
        if changed && DocMapper::check_grown(config).is_err() {
            *config = before;
            (refused, changed) = settle(config, brought, last_rounds, true)?;
        }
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

/// What is left for another round.
#[derive(Default)]
struct Waiting {
    by: HashSet<usize>,
    /// The fields of all that waits or was refused, as those see them. Two that
    /// do not agree on one are not in the same of these.
    views: Vec<Mapping>,
    /// Whether everything after it waits as well.
    all: bool,
}

impl Waiting {
    fn add(&mut self, by: usize, fields: &NewFields) {
        self.by.insert(by);
        let agrees = self.views.iter().position(|view| !view.contradicts(fields));
        let at = agrees.unwrap_or_else(|| {
            self.views.push(Mapping::default());
            self.views.len() - 1
        });
        self.views[at].add_missing(fields);
        self.all |= self.views.len() > MAX_VIEWS;
    }

    /// Whether these fields might be others, or find no room, after what waits.
    fn holds_up(&self, by: usize, fields: &NewFields, config: &IndexConfig) -> bool {
        if self.views.is_empty() {
            return self.all;
        }
        let waiting = self.views.iter().map(Mapping::num_fields).sum::<usize>();
        let fields_then = config.mapping.num_fields() + waiting + fields.num_fields();
        self.all
            || self.by.contains(&by)
            || fields_then as u64 > config.max_fields()
            || self.views.iter().any(|view| view.contradicts(fields))
    }
}

/// Adds to the mapping what can be added in this round. Returns what cannot
/// ever be, by its number, and whether the mapping has changed. If it is
/// `checked`, each addition is, rather than nothing.
fn settle(
    config: &mut IndexConfig,
    brought: &[Brought],
    last_rounds: bool,
    checked: bool,
) -> Result<(HashMap<usize, Error>, bool)> {
    let (mut refused, mut changed, mut waiting) = (HashMap::new(), false, Waiting::default());
    // All fields so far, if anybody asks.
    let mut seen = brought.iter().any(|one| !one.what.is_fields()).then(Mapping::default);
    for (number, Brought { by, what }) in brought.iter().enumerate() {
        let fields = match what {
            What::Fields(fields) => fields,
            What::Refused(path, why) => {
                let is_new = seen.as_ref().is_some_and(|seen| seen.has(path));
                // With less room it might have been left out.
                let had_more_room = config.room().is_some() && (changed || !waiting.by.is_empty());
                if is_new || had_more_room {
                    waiting.all = true;
                } else if !waiting.all && !waiting.by.contains(by) {
                    refused.insert(number, why.clone());
                }
                continue;
            }
        };
        if let Some(seen) = &mut seen {
            seen.add_missing(fields);
        }
        let waits = waiting.holds_up(*by, fields, config) || config.mapping.differs(fields);
        if waits && !last_rounds {
            waiting.add(*by, fields);
            continue;
        }
        let added = if checked { discover_checked(config, fields)? } else { told(config.discover(fields))? };
        match added {
            Ok(added) => changed |= added,
            // What there is no room for is left out in another round.
            Err(Error::Conflict(_)) => waiting.add(*by, fields),
            Err(why) => {
                waiting.add(*by, fields);
                refused.insert(number, why);
            }
        }
    }
    Ok((refused, changed))
}

/// Adds fields unless the mapping could not be used with them, which is the
/// inner error.
fn discover_checked(config: &mut IndexConfig, fields: &NewFields) -> Result<Result<bool>> {
    let mut with = config.clone();
    let added = with.discover(fields);
    if added.is_ok()
        && let Err(why) = DocMapper::check_series(&with)
    {
        // Said of the index as it would be, not of the document.
        return Ok(Err(why));
    }
    let added = told(added.and_then(|added| DocMapper::check_grown(&with).map(|()| added)))?;
    if added.is_ok() {
        *config = with;
    }
    Ok(added)
}

/// What came of adding the fields of a document, with an error of its own.
fn told(added: Result<bool>) -> Result<Result<bool>> {
    Ok(match added {
        Ok(_) | Err(Error::Conflict(_)) => added,
        Err(why) => Err(not_added(why)?),
    })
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
