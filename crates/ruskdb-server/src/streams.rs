//! Data streams: creating them, having them go on with a new index, and what
//! may be written to them.
//!
//! The registry says which indexes a stream has. An index is therefore
//! created before it becomes part of a stream, and deleted after it has been
//! taken out. A node that stops in between leaves an index that belongs to no
//! stream; the next one then has a higher number.

mod aging;
mod failures;
mod lifecycle;
mod logs;
mod own;
mod times;

use std::time::Duration;

use ruskdb_common::{Error, IndexConfig, IndexMode, Problem, Result, TIMESTAMP};
use ruskdb_ingest::{Action, Condition, DocInput};
use ruskdb_metastore::aliases::{Aliases, Change};
use ruskdb_metastore::names::{Destination, Within, date_name};
use ruskdb_metastore::streams::{index_name, no_such_stream, validate_stream_name};
use ruskdb_metastore::{
    Alias, Backing, Expired, Failures, Manifest, Own, Row, Stream, Streams, WhileCopied, now_ms,
};
use serde_json::json;

pub(crate) use self::aging::{
    Aging, Limits, check, describe, lifecycle_of, named_policy, origin, parse_interval, policy_of,
    prefers_policy, thins_out,
};
pub(crate) use self::failures::{Fate, Kept, Refused, fate_of, with_suppressed};
pub use self::lifecycle::keep_to_lifecycles;
pub(crate) use self::logs::{LOGS, LogStreams, may_be_logs};
pub(crate) use self::own::{Outlook, Reach, content_of, next_config, reach};
pub(crate) use self::times::{joined, prepare};
use crate::Node;
use crate::api::settings;
use crate::templates::{Design, IndexTemplate, StreamTemplate, Templates};
use crate::warnings::about_dots;

/// Numbers to try for a new index, should those before be taken.
const MAX_TRIES: u64 = 100;

/// What a request says about where its documents go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Goal {
    /// The name must be an alias.
    pub require_alias: bool,
    /// The name must be a data stream, or one that is about to be created.
    pub require_data_stream: bool,
}

/// A change of which indexes a stream has.
#[derive(Debug, Clone)]
pub struct StreamAction {
    pub kind: ActionKind,
    pub stream: String,
    pub row: Row,
    pub index: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Add,
    Remove,
    /// Takes the index out and deletes it.
    Delete,
}

pub(crate) fn only_creates() -> Error {
    Error::invalid("only write ops with an op_type of create are allowed in data streams")
}

/// Refuses what must not be written to where a `name` has led, and routes
/// the rest as the name says.
pub(crate) fn admit(name: &str, to: &Destination, doc: &mut DocInput) -> Result<()> {
    if let Some(within) = &to.within {
        check_write(within, doc)?;
    }
    doc.routing = routed(name, to.routing.as_ref(), doc.routing.take())?;
    Ok(())
}

/// The routing of a document that is named with the routing `given`, through
/// an alias that has `own` for all its documents.
pub(crate) fn routed(alias: &str, own: Option<&String>, given: Option<String>) -> Result<Option<String>> {
    match (own, given) {
        (Some(own), Some(given)) if *own != given => Err(Error::invalid(format!(
            "Alias [{alias}] has index routing associated with it [{own}], and was provided with routing \
             value [{given}], rejecting operation"
        ))),
        (own, given) => Ok(given.or_else(|| own.cloned())),
    }
}

/// Refuses what must not be done to a data stream, or directly to one of its
/// indexes.
fn check_write(within: &Within, doc: &DocInput) -> Result<()> {
    let stream = &within.stream;
    let refuse = |what: &str| {
        Err(Error::invalid(format!(
            "index request with {what} targeting backing indices is disallowed, target corresponding data stream \
             [{stream}] instead"
        )))
    };
    match (&doc.action, within.direct) {
        (Action::Create, true) => refuse("op_type=create"),
        (Action::Index, true)
            if !matches!(doc.condition, Some(Condition::SeqNo { .. } | Condition::Unchanged { .. })) =>
        {
            refuse("op_type=index and no if_primary_term and if_seq_no set")
        }
        (_, true) => Ok(()),
        (Action::Create, false) if doc.routing.is_some() && !within.allow_custom_routing => {
            Err(Error::invalid(format!(
                "index request targeting data stream [{stream}] specifies a custom routing but the \
                 [allow_custom_routing] setting was not enabled in the data stream's template."
            )))
        }
        (Action::Create, false) => Ok(()),
        (_, false) => Err(only_creates()),
    }
}

/// Refuses what aliases of indexes may have and those of streams may not.
pub(crate) fn check_alias_of_stream(alias: &Alias) -> Result<()> {
    let refuse =
        |what: &str| Err(Error::invalid(format!("aliases that point to data streams don't support {what}")));
    if alias.index_routing.is_some() || alias.search_routing.is_some() {
        return refuse("routing");
    }
    if alias.is_hidden == Some(true) {
        return refuse("is_hidden");
    }
    Ok(())
}

/// The template for a data stream of this name.
fn template_of<'a>(templates: &'a Templates, name: &str) -> Result<&'a IndexTemplate> {
    match templates.matching(name, false) {
        None => Err(Error::invalid(format!("no matching index template found for data stream [{name}]"))),
        Some((template, IndexTemplate { data_stream: None, .. })) => Err(Error::invalid(format!(
            "matching index template [{template}] for data stream [{name}] has no data stream template"
        ))),
        Some((_, template)) => Ok(template),
    }
}

/// A stream that is about to be created with these indexes.
/// A stream as its template would have it. What that says later is only for
/// its indexes.
fn begin(about: StreamTemplate, design: &Design, generation: u64, indexes: Vec<Backing>) -> Result<Stream> {
    Ok(Stream {
        id: ulid::Ulid::new().to_string().to_lowercase(),
        generation,
        indexes,
        hidden: about.hidden,
        allow_custom_routing: about.allow_custom_routing,
        rollover_on_write: false,
        own: Own::default(),
        lifecycle: design.lifecycle()?,
        failures: Failures { options: design.failure_options()?, ..Failures::default() },
    })
}

/// The name of the index a stream has with this number, if created now.
pub(crate) fn name_today(stream: &str, row: Row, generation: u64) -> Result<String> {
    Ok(index_name(stream, row, &date_name("<{now/d}>", now_ms())?, generation))
}

/// Makes an index fit to be part of a stream.
fn adopt(config: &mut IndexConfig) -> Result<()> {
    if config.mapping.get(TIMESTAMP).is_none() {
        let name = &config.name;
        return Err(Error::invalid(format!(
            "backing index [{name}] must have mappings for a timestamp field"
        )));
    }
    settings::apply(config, &json!({ "hidden": true }))?;
    config.mapping.options.insert("_data_stream_timestamp".into(), json!({ "enabled": true }));
    config.mapping.check_timestamp()
}

/// Takes that back. `before` is what the index was like.
fn release(config: &mut IndexConfig, before: &IndexConfig) {
    let (hidden, enabled) = ("hidden", "_data_stream_timestamp");
    match before.settings.get(hidden) {
        Some(value) => config.settings.insert(hidden.into(), value.clone()),
        None => config.settings.remove(hidden),
    };
    match before.mapping.options.get(enabled) {
        Some(value) => config.mapping.options.insert(enabled.into(), value.clone()),
        None => config.mapping.options.remove(enabled),
    };
}

/// What the index is wanted for that a name to write to stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// To look at it or to change it as it is. Nothing comes to be by that.
    Use,
    /// To put documents there. If the name is one for a data stream, that is
    /// created if it `may_create` it, and one that has been told to roll over
    /// with the next document does so. As in Elasticsearch that has happened
    /// even if none of the documents can be taken.
    Add { may_create: bool },
}

impl Node {
    /// Where documents written under a name go to.
    pub async fn index_to_write(
        &self,
        name: &str,
        goal: Goal,
        purpose: Purpose,
    ) -> Result<Destination<'static>> {
        let look_up = async |staleness| {
            let to = self.metastore.index_to_write(name, goal.require_alias, staleness).await?;
            Ok::<_, Error>(to.into_owned())
        };
        let mut to = look_up(self.config.search.manifest_staleness).await?;
        let mut known = self.is_known(&to.index);
        if !known {
            // About to be created, unless it has become an alias elsewhere.
            to = look_up(Duration::ZERO).await?;
            known = to.within.is_some() || self.is_index(&to.index).await?;
        }
        if !known && purpose == (Purpose::Add { may_create: true }) {
            let templates = self.templates().await?;
            let template = templates.matching(&to.index, false).map(|(_, template)| template);
            if template.is_some_and(|template| template.data_stream.is_some()) {
                self.create_automatically(&templates, &to.index, false).await?;
                to = look_up(Duration::ZERO).await?;
            }
        }
        if goal.require_data_stream && to.within.as_ref().is_none_or(|within| within.direct) {
            let index = &to.index;
            if known {
                let reason = format!(
                    "[require_data_stream] request flag is [true] and [{index}] is not a data stream"
                );
                return Err(Problem::new(404, "resource_not_found_exception", reason).into());
            }
            let reason = format!(
                "no such index [{index}] and the index creation request requires a data stream, but no matching \
                 index template with data stream template was found for it"
            );
            let problem = Problem::new(404, "index_not_found_exception", reason);
            return Err(problem.with("index_uuid", "_na_").with("index", index.as_ref()).into());
        }
        if purpose != Purpose::Use
            && let Some(within) = &to.within
            && within.rollover_on_write
            && !within.direct
        {
            let stream = self.stream(&within.stream).await?;
            if stream.rollover_on_write {
                match self.move_on(&within.stream, Row::Data, &stream).await {
                    // Someone else has just done it.
                    Ok(_) | Err(Error::Conflict(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            to = look_up(Duration::ZERO).await?;
        }
        Ok(to)
    }

    /// Creates a stream for documents that are about to be written.
    async fn create_automatically(&self, templates: &Templates, name: &str, failures: bool) -> Result<()> {
        self.check_automatic(templates, name).await?;
        match self.create_stream_with(name, failures).await {
            // Someone else has just done it.
            Err(Error::Problem(problem)) if problem.kind == "resource_already_exists_exception" => Ok(()),
            result => result,
        }
    }

    /// A stream as it is right now.
    pub(crate) async fn stream(&self, name: &str) -> Result<Stream> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        streams.get(name).cloned().ok_or_else(|| no_such_stream(name))
    }

    /// Creates a data stream as its template says, with its first index.
    pub async fn create_stream(&self, name: &str) -> Result<()> {
        self.create_stream_with(name, false).await
    }

    /// The same, with the first index of its failure store if one is needed
    /// at once.
    async fn create_stream_with(&self, name: &str, with_failures: bool) -> Result<()> {
        validate_stream_name(name)?;
        let name = &*date_name(name, now_ms())?;
        let templates = self.templates().await?;
        let template = template_of(&templates, name)?;
        let about = template.data_stream.unwrap_or_default();
        if self.metastore.streams(Duration::ZERO).await?.get(name).is_some() {
            let reason = format!("data_stream [{name}] already exists");
            return Err(Problem::bad("resource_already_exists_exception", reason).into());
        }
        self.check_not_taken(name).await?;
        let design = templates.compose(name, template, &[])?;
        design.aliases.values().try_for_each(check_alias_of_stream)?;

        let mut stream = begin(about, &design, 1, Vec::new())?;

        let (first, generation) = self.create_backing(&templates, name, 1, &Own::default(), &[]).await?;
        (stream.generation, stream.indexes) = (generation, vec![first.clone()]);
        if with_failures {
            match self.create_failures(name, generation).await {
                Ok((store, _)) => stream.failures.indexes.push(store),
                Err(error) => {
                    self.discard(&first).await;
                    return Err(error);
                }
            }
        }
        let created = async {
            let mut writers = Vec::new();
            let edit = |all: &mut Aliases, streams: &mut Streams| {
                streams.create(name, stream.clone())?;
                let takes = |(_, alias): &(&String, &Alias)| alias.is_write_index == Some(true);
                writers = all.writers(design.aliases.iter().filter(takes).map(|(name, _)| name));
                all.change(design.aliases.iter().map(|(alias, options)| Change::AddToStream {
                    stream: name.to_string(),
                    id: stream.id.clone(),
                    name: alias.clone(),
                    alias: options.clone(),
                }))
            };
            self.metastore.change_names(edit).await?;
            // An index or an alias of that name may have been created
            // meanwhile. Whoever did looks here after that, so one of the two
            // sees the other.
            let Err(error) = self.check_not_taken(name).await else { return Ok(()) };
            self.forget_streams(&[name.to_string()]).await?;
            if !writers.is_empty() {
                self.metastore.change_names(|all, _| all.restore_writers(&writers)).await?;
            }
            Err(error)
        };
        if let Err(error) = created.await {
            for unused in stream.all() {
                self.discard(unused).await;
            }
            return Err(error);
        }
        about_dots(name);
        tracing::info!(stream = name, index = first.index, "data stream created");
        Ok(())
    }

    /// Refuses a name for a stream that an index or an alias has.
    async fn check_not_taken(&self, name: &str) -> Result<()> {
        if self.is_index(name).await? {
            let reason = format!("data stream [{name}] conflicts with an index of that name");
            return Err(Problem::new(500, "illegal_state_exception", reason).into());
        }
        if self.metastore.is_alias(name, Duration::ZERO).await? {
            let reason = format!("data stream [{name}] conflicts with an alias of that name");
            return Err(Problem::new(500, "illegal_state_exception", reason).into());
        }
        Ok(())
    }

    /// Creates an index for a stream, with the first number from `generation`
    /// on that is free. `others` are the indexes the stream has.
    async fn create_backing(
        &self,
        templates: &Templates,
        stream: &str,
        generation: u64,
        own: &Own,
        others: &[Backing],
    ) -> Result<(Backing, u64)> {
        let mut periods = None;
        for generation in generation..generation.saturating_add(MAX_TRIES) {
            let mut design =
                own::design(templates, stream, &name_today(stream, Row::Data, generation)?, own)?;
            adopt(&mut design.config)?;
            // Searches for a time then leave out what is of another.
            design.config.timestamp_field.get_or_insert_with(|| TIMESTAMP.into());
            if design.config.mode() == IndexMode::TimeSeries {
                if periods.is_none() {
                    periods = Some(self.periods(others).await?);
                }
                let periods = periods.as_deref().unwrap_or_default();
                prepare(&mut design.config, periods.iter().map(|(_, period)| period.until).max())?;
                times::check_apart(&design.config, periods)?;
            }
            match self.create_index_with(design.config, Default::default()).await {
                Err(Error::AlreadyExists(_)) => {}
                created => return Ok((Backing::of(&*created?), generation)),
            }
        }
        Err(Error::Unavailable(format!("found no name for a new index of data stream [{stream}]")))
    }

    /// Deletes an index that did not become part of a stream after all.
    async fn discard(&self, unused: &Backing) {
        if let Err(error) = self.delete_index_regardless(&unused.index).await {
            tracing::warn!(index = unused.index, %error, "could not delete an index that was not used");
        }
    }

    /// Has a stream go on with a new index, whose name is returned. Fails
    /// with a conflict if somebody else has done that since `seen`.
    pub(crate) async fn move_on(&self, name: &str, row: Row, seen: &Stream) -> Result<String> {
        let generation = seen.generation + 1;
        let (next, generation) = match row {
            Row::Data => {
                let templates = self.templates().await?;
                self.create_backing(&templates, name, generation, &seen.own, &seen.indexes).await?
            }
            Row::Failures => self.create_failures(name, generation).await?,
        };
        let last = seen.row(row).last();
        let ended_at = match last {
            Some(last) => self.ended_now(&last.index).await,
            None => None,
        };
        let edit = |streams: &mut Streams| {
            if streams.get(name).is_some_and(|stream| stream.id != seen.id) {
                return Err(Error::Conflict(format!("data stream [{name}] is another by now")));
            }
            if row == Row::Data && streams.get(name).is_some_and(|stream| stream.own != seen.own) {
                let what = "settings or mappings";
                return Err(Error::Conflict(format!("{what} of data stream [{name}] have just changed")));
            }
            streams.move_on(name, row, last, next.clone(), generation, ended_at)
        };
        if let Err(error) = self.metastore.registry().update(edit).await {
            self.discard(&next).await;
            return Err(error);
        }
        let old = last.map(|last| &last.index);
        tracing::info!(stream = name, ?old, new = next.index, "data stream rolled over");
        Ok(next.index)
    }

    async fn forget_streams(&self, names: &[String]) -> Result<Vec<Stream>> {
        let edit = |aliases: &mut Aliases, streams: &mut Streams| {
            let gone = names.iter().filter_map(|name| streams.delete(name)).collect();
            aliases.change(names.iter().map(|name| Change::Forget { index: name.clone() }))?;
            Ok(gone)
        };
        self.metastore.change_names(edit).await
    }

    /// Deletes data streams with all their indexes. Once started this is seen
    /// through even if the caller goes away.
    pub async fn delete_streams(&self, names: Vec<String>) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        // Afterwards it is too late to refuse.
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let backing = names.iter().filter_map(|name| streams.get(name)).flat_map(Stream::all);
        let backing: Vec<String> = backing.map(|backing| backing.index.clone()).collect();
        self.check_deletable(&backing).await?;
        let node = self.clone();
        let deletion = tokio::spawn(async move {
            let gone = node.forget_streams(&names).await?;
            tracing::info!(streams = names.join(","), "data streams deleted");
            let mut outcome = Ok(());
            for backing in gone.iter().flat_map(Stream::all) {
                match node.metastore.refresh(&backing.index).await {
                    // The name is that of another index by now.
                    Ok(manifest) if manifest.uuid != backing.uuid => continue,
                    _ => {}
                }
                match node.delete_index_regardless(&backing.index).await {
                    Ok(()) | Err(Error::NotFound(_)) => {}
                    // Nobody would find the others any more.
                    Err(e) => outcome = outcome.and(Err(e)),
                }
            }
            outcome
        });
        deletion.await.map_err(Error::internal)?
    }

    /// Takes an index that is about to be deleted out of its stream. Returns
    /// whether it was part of one.
    pub(crate) async fn take_out_of_stream(&self, index: &str, while_copied: WhileCopied) -> Result<bool> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let Some((name, stream)) = streams.of(index) else { return Ok(false) };
        if let Some(row) = stream.writes_to(index) {
            let what = if row == Row::Failures { "failure store write index" } else { "write index" };
            return Err(Error::invalid(format!(
                "index [{index}] is the {what} for data stream [{name}] and cannot be deleted"
            )));
        }
        let is_failure = stream.failures.indexes.iter().any(|backing| backing.index == index);
        let row = if is_failure { Row::Failures } else { Row::Data };
        if while_copied == WhileCopied::Refuse {
            self.check_not_copied(&[index.to_string()]).await?;
        }
        let edit = |streams: &mut Streams| streams.remove_index(name, row, index);
        self.metastore.registry().update(edit).await.map(|()| true)
    }

    /// Adds indexes to streams and takes some out, all at once.
    pub async fn modify_streams(&self, actions: &[StreamAction]) -> Result<()> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let no_such = |what: &str, name: &str| Error::invalid(format!("{what} [{name}] not found"));
        let mut indexes = Vec::with_capacity(actions.len());
        for StreamAction { kind, stream, row, index } in actions {
            if streams.get(stream).is_none() {
                return Err(no_such("data stream", stream));
            }
            let manifest = match self.metastore.refresh(index).await {
                Err(Error::NotFound(_)) => return Err(no_such("index", index)),
                manifest => manifest?,
            };
            if *kind == ActionKind::Add {
                self.check_can_join(&streams, stream, *row, &manifest).await?;
            }
            indexes.push(manifest);
        }
        let edit = |streams: &mut Streams, expired: &mut Expired| {
            let change = |(action, manifest): (&StreamAction, &Manifest)| {
                let StreamAction { kind, stream, row, index } = action;
                match kind {
                    ActionKind::Add => {
                        expired.take_back(index, &manifest.uuid)?;
                        streams.add(stream, *row, Backing::of(manifest))
                    }
                    ActionKind::Remove | ActionKind::Delete => streams.remove_index(stream, *row, index),
                }
            };
            actions.iter().zip(&indexes).map(|(action, manifest)| (action, &**manifest)).try_for_each(change)
        };
        // Nothing is done to the indexes if this is refused.
        let registry = self.metastore.registry();
        let (streams, expired) = registry.read_both::<Streams, Expired>(Duration::ZERO).await?;
        edit(&mut Streams::clone(&streams), &mut Expired::clone(&expired))?;
        let doomed = actions.iter().filter(|action| action.kind == ActionKind::Delete);
        self.check_deletable(&doomed.map(|action| action.index.clone()).collect::<Vec<_>>()).await?;
        let added = actions.iter().zip(&indexes).filter(|(action, _)| action.kind == ActionKind::Add);
        let added: Vec<&Manifest> = added.map(|(_, manifest)| &**manifest).collect();
        self.adopting(&added, registry.update_both(edit)).await?;
        for (action, manifest) in actions.iter().zip(&indexes) {
            match action.kind {
                ActionKind::Add => {}
                ActionKind::Remove => {
                    let show =
                        |config: &mut IndexConfig| settings::apply(config, &json!({ "hidden": false }));
                    self.reconfigure(manifest, show).await?;
                }
                ActionKind::Delete => self.delete_index_regardless(&action.index).await?,
            }
        }
        Ok(())
    }

    async fn check_can_join(
        &self,
        streams: &Streams,
        stream: &str,
        row: Row,
        manifest: &Manifest,
    ) -> Result<()> {
        let index = &manifest.config.name;
        let backing = Backing::of(manifest);
        if !streams.get(stream).is_some_and(|stream| stream.has(row, &backing)) {
            streams.check_free(&backing, stream)?;
        }
        let aliases = self.metastore.aliases(Duration::ZERO).await?;
        let names: Vec<&str> = aliases.of(index, &manifest.uuid).map(|(name, _)| name).collect();
        if !names.is_empty() {
            let (what, verb) = if names.len() == 1 { ("alias", "is") } else { ("aliases", "are") };
            return Err(Error::invalid(format!(
                "cannot add index [{index}] to data stream [{stream}] until its {what} [{}] {verb} removed",
                names.join(", ")
            )));
        }
        adopt(&mut manifest.config.clone())
    }

    /// Makes indexes fit to be part of a stream, and then has them join. If
    /// that fails they are as they were.
    async fn adopting<T>(&self, indexes: &[&Manifest], join: impl Future<Output = Result<T>>) -> Result<T> {
        let joined = async {
            // An index may be like this for a moment without being part of
            // the stream, but not the other way round.
            for manifest in indexes {
                self.reconfigure(manifest, adopt).await?;
            }
            join.await
        };
        let joined = joined.await;
        if joined.is_err() {
            for manifest in indexes {
                if let Err(error) = self.release(manifest).await {
                    let index = &manifest.config.name;
                    tracing::warn!(index, %error, "an index that has not joined a data stream is still hidden");
                }
            }
        }
        joined
    }

    /// Makes an index again what it was before it was to join a stream,
    /// unless it is in one by now: somebody else may have been faster, or the
    /// answer that it has joined was lost.
    async fn release(&self, before: &Manifest) -> Result<()> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let of_stream = streams.of(&before.config.name);
        if of_stream.is_some_and(|(_, stream)| stream.all().any(|backing| backing.uuid == before.uuid)) {
            return Ok(());
        }
        let release = |config: &mut IndexConfig| {
            release(config, &before.config);
            Ok(())
        };
        self.reconfigure(before, release).await.map(|_| ())
    }

    /// Makes an alias a data stream that has the indexes of the alias.
    pub async fn migrate_to_stream(&self, alias: &str) -> Result<()> {
        let missing = || Error::invalid(format!("alias [{alias}] does not exist"));
        if !self.metastore.is_alias(alias, Duration::ZERO).await? {
            return Err(missing());
        }
        let aliases = self.metastore.aliases(Duration::ZERO).await?;
        let members = aliases.members(alias);
        let mut indexes = Vec::with_capacity(members.len());
        for member in members {
            let manifest = self.metastore.refresh(&member.index).await.map_err(|_| missing())?;
            if manifest.uuid != member.uuid {
                return Err(missing());
            }
            let Alias { filter, index_routing, search_routing, .. } = &member.alias;
            if filter.is_some() || index_routing.is_some() || search_routing.is_some() {
                return Err(Error::invalid(format!(
                    "alias [{alias}] may not have custom filtering or routing"
                )));
            }
            indexes.push((manifest, member.alias.is_write_index == Some(true) || members.len() == 1));
        }
        let shared: Vec<&str> = members
            .iter()
            .filter(|member| aliases.of(&member.index, &member.uuid).any(|(name, _)| name != alias))
            .map(|member| member.index.as_str())
            .collect();
        if !shared.is_empty() {
            return Err(Error::invalid(format!(
                "other aliases referencing indices [{}] must be removed before migrating to a data stream",
                shared.join(", ")
            )));
        }
        if !indexes.iter().any(|(_, writes)| *writes) {
            return Err(Error::invalid(format!("alias [{alias}] must specify a write index")));
        }
        validate_stream_name(alias)?;
        let templates = self.templates().await?;
        let template = template_of(&templates, alias)?;
        let about = template.data_stream.unwrap_or_default();
        let design = templates.compose(alias, template, &[])?;
        // The last one takes new documents.
        indexes.sort_by_key(|(_, writes)| *writes);
        for (manifest, _) in &indexes {
            adopt(&mut manifest.config.clone())?;
        }
        let backing = indexes.iter().map(|(manifest, _)| Backing::of(manifest)).collect();
        let stream = begin(about, &design, 1, backing)?;
        let edit = |all: &mut Aliases, streams: &mut Streams| {
            if all.members(alias) != members {
                return Err(Error::Conflict(format!("alias [{alias}] has been changed meanwhile")));
            }
            all.change(
                members
                    .iter()
                    .map(|member| Change::Remove { index: member.index.clone(), name: alias.to_string() }),
            )?;
            streams.create(alias, stream.clone())
        };
        let manifests: Vec<&Manifest> = indexes.iter().map(|(manifest, _)| &**manifest).collect();
        self.reclaim(&manifests).await?;
        self.adopting(&manifests, self.metastore.change_names(edit)).await
    }

    /// Refuses an index whose name a stream has.
    pub(crate) async fn check_not_a_stream(&self, index: &str) -> Result<()> {
        match self.metastore.streams(Duration::ZERO).await?.get(index) {
            Some(_) => {
                let reason = format!("Invalid index name [{index}], already exists as data stream");
                let problem = Problem::bad("invalid_index_name_exception", reason);
                Err(problem.with("index_uuid", "_na_").with("index", index).into())
            }
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use ruskdb_common::Mapping;

    use super::*;
    use crate::NodeConfig;

    /// Whatever keeps an index from joining comes after it was made to fit.
    #[tokio::test]
    async fn an_index_that_has_not_joined_is_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(NodeConfig::in_memory(dir.path())).unwrap();
        let mapping = json!({ "properties": { "@timestamp": { "type": "date" } } });
        let mapping = Mapping::from_request(&mapping).unwrap();
        let config = IndexConfig { name: "a".into(), mapping, ..IndexConfig::default() };
        let before = node.create_index(config).await.unwrap();
        let is_hidden = async || node.metastore.refresh("a").await.unwrap().config.is_hidden();
        let refused = async {
            assert!(is_hidden().await);
            Err::<(), _>(Error::invalid("no"))
        };
        assert!(node.adopting(&[&before], refused).await.unwrap_err().to_string().contains("no"));
        assert!(!is_hidden().await);
        // It has joined, but the answer got lost, or somebody else was faster.
        let lost = async {
            let stream = Stream { indexes: vec![Backing::of(&before)], ..some_stream() };
            node.metastore.change_names(|_, streams| streams.create("s", stream.clone())).await?;
            Err::<(), _>(Error::internal("lost"))
        };
        assert!(node.adopting(&[&before], lost).await.unwrap_err().to_string().contains("lost"));
        assert!(is_hidden().await);
    }

    fn some_stream() -> Stream {
        Stream {
            id: "1".into(),
            generation: 1,
            indexes: Vec::new(),
            hidden: false,
            allow_custom_routing: false,
            rollover_on_write: false,
            own: Own::default(),
            lifecycle: None,
            failures: Failures::default(),
        }
    }

    /// As in Elasticsearch 9.6.
    #[test]
    fn what_may_be_written() {
        let allowed = |direct, allow_custom_routing, action, condition, routing: Option<&str>| {
            let within =
                Within { stream: "s".into(), direct, allow_custom_routing, rollover_on_write: false };
            let routing = routing.map(str::to_string);
            check_write(&within, &DocInput { action, condition, routing, ..Default::default() }).is_ok()
        };
        let seq_no = Some(Condition::SeqNo { seq_no: 1, primary_term: 1 });
        let external = Some(Condition::External { version: 1, or_equal: false });
        for (direct, action, condition, expected) in [
            (false, Action::Create, None, true),
            (false, Action::Index, None, false),
            (false, Action::Index, seq_no, false),
            (false, Action::Delete, None, false),
            (true, Action::Create, None, false),
            (true, Action::Index, None, false),
            (true, Action::Index, external, false),
            (true, Action::Index, seq_no, true),
            (true, Action::Delete, None, true),
        ] {
            assert_eq!(
                allowed(direct, false, action.clone(), condition, None),
                expected,
                "{direct} {action:?}"
            );
        }
        assert!(!allowed(false, false, Action::Create, None, Some("r")));
        assert!(allowed(false, true, Action::Create, None, Some("r")));
    }
}
