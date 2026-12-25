//! Changing aliases, and creating indexes that have some from the start.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{Error, IndexConfig, IndexMode, Problem, Result, StoredScripts};
use ruskdb_metastore::aliases::{Change, invalid_alias, validate_alias_name};
use ruskdb_metastore::names::{date_name, matches};
use ruskdb_metastore::{Alias, Aliases, Expand, Manifest, Streams, now_ms};
use serde_json::Value;

use crate::Node;
use crate::streams::check_alias_of_stream;

/// Largest filter of an alias. The registry holds all of them.
const MAX_FILTER_BYTES: usize = 256 << 10;

/// One of the things a request to change aliases asks for.
#[derive(Debug, Clone)]
pub enum AliasAction {
    Add {
        indexes: Vec<String>,
        names: Vec<String>,
        alias: Alias,
    },
    /// Unless `must_exist` it is enough that something else has been done.
    Remove {
        indexes: Vec<String>,
        names: Vec<String>,
        must_exist: bool,
    },
    RemoveIndex {
        indexes: Vec<String>,
    },
}

/// What became of an action.
#[derive(Debug, Clone, PartialEq)]
pub struct AliasOutcome {
    pub action: &'static str,
    pub indexes: Vec<String>,
    pub names: Vec<String>,
    /// There was no such alias to remove.
    pub missing: bool,
}

pub fn no_such_aliases(names: &[String]) -> Problem {
    let names = names.join(",");
    Problem::new(404, "aliases_not_found_exception", format!("aliases [{names}] missing"))
        .with("resource.type", "aliases")
        .with("resource.id", names)
}

/// An index or a data stream that is given aliases, or loses some.
#[derive(Debug, Clone)]
struct Owner {
    name: String,
    /// The uuid of the index, or the id of the stream.
    id: String,
}

/// An action with what it is about looked up.
struct Ready {
    action: AliasAction,
    owners: Vec<Owner>,
}

fn same_name(alias: &str) -> Error {
    invalid_alias(alias, "an index exists with the same name as the alias")
}

/// The error for a new index whose name is taken by an alias.
pub(crate) fn is_an_alias(index: &str) -> Error {
    let reason = format!("Invalid index name [{index}], already exists as alias");
    Problem::bad("invalid_index_name_exception", reason)
        .with("index_uuid", "_na_")
        .with("index", index)
        .into()
}

impl Node {
    /// Refuses aliases that could not be used.
    pub(crate) async fn check_aliases(
        &self,
        config: &IndexConfig,
        aliases: &BTreeMap<String, Alias>,
    ) -> Result<()> {
        let scripts = match aliases.values().any(|alias| alias.filter.is_some()) {
            true => self.stored_scripts().await?,
            false => Arc::default(),
        };
        self.check_aliases_with(config, aliases, &scripts)
    }

    /// The scripts of the cluster as they are right now.
    pub(crate) async fn stored_scripts(&self) -> Result<Arc<StoredScripts>> {
        self.metastore.registry().read(Duration::ZERO).await
    }

    /// The same where the scripts that filters may call are known.
    pub(crate) fn check_aliases_with(
        &self,
        config: &IndexConfig,
        aliases: &BTreeMap<String, Alias>,
        scripts: &Arc<StoredScripts>,
    ) -> Result<()> {
        for (name, alias) in aliases {
            validate_alias_name(name)?;
            if alias.index_routing.as_ref().is_some_and(|routing| routing.contains(',')) {
                let reason = format!("alias [{name}] has several index routing values associated with it");
                return Err(Error::invalid(reason));
            }
            let is_routed = alias.index_routing.is_some() || alias.search_routing.is_some();
            if is_routed && config.mode() == IndexMode::TimeSeries {
                return Err(Error::invalid(ruskdb_split::NO_ROUTING));
            }
            let Some(filter) = &alias.filter else { continue };
            if filter.to_string().len() > MAX_FILTER_BYTES {
                let most = MAX_FILTER_BYTES >> 10;
                return Err(Error::invalid(format!(
                    "the filter of alias [{name}] is larger than {most} KiB"
                )));
            }
            self.search.check_query(config, filter, scripts).map_err(|cause| {
                let reason = format!("failed to parse filter for alias [{name}]");
                let problem = Problem::bad("illegal_argument_exception", reason);
                match cause {
                    Error::Problem(cause) => problem.because(*cause),
                    cause => problem.because(Problem::bad("parsing_exception", cause.to_string())),
                }
            })?;
        }
        Ok(())
    }

    /// Whether there is an index of this name right now.
    pub(crate) async fn is_index(&self, name: &str) -> Result<bool> {
        match self.metastore.refresh(name).await {
            Ok(_) | Err(Error::Internal(_)) => Ok(true),
            Err(Error::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether this is an alias right now.
    pub(crate) async fn is_alias(&self, name: &str) -> Result<bool> {
        self.metastore.is_alias(name, Duration::ZERO).await
    }

    /// Gives an index that has just been created its aliases, and makes sure
    /// that its name has not become one or that of a data stream. If either fails it is deleted.
    pub(crate) async fn settle_aliases(
        &self,
        manifest: &Manifest,
        aliases: &BTreeMap<String, Alias>,
    ) -> Result<()> {
        let index = &manifest.config.name;
        let settled = async {
            for alias in aliases.keys() {
                if self.is_index(alias).await? {
                    return Err(same_name(alias));
                }
            }
            if !aliases.is_empty() {
                let add = |(name, alias): (&String, &Alias)| Change::Add {
                    index: index.clone(),
                    uuid: manifest.uuid.clone(),
                    name: name.clone(),
                    alias: alias.clone(),
                };
                let edit = |all: &mut Aliases, _: &mut Streams| all.change(aliases.iter().map(add));
                self.metastore.change_names(edit).await?;
                for alias in aliases.keys() {
                    if self.is_index(alias).await? {
                        return Err(same_name(alias));
                    }
                }
            }
            if self.is_alias(index).await? {
                return Err(is_an_alias(index));
            }
            self.check_not_a_stream(index).await
        };
        let Err(error) = settled.await else { return Ok(()) };
        if let Err(undo) = self.delete_index(index).await {
            tracing::warn!(index, error = %undo, "could not delete an index that failed to get its aliases");
        }
        Err(error)
    }

    /// Forgets the aliases of a deleted index. Nobody uses them any more, so
    /// it does no harm if this is interrupted.
    pub(crate) async fn forget_aliases(&self, index: &str) -> Result<()> {
        let forget = |all: &mut Aliases| all.change([Change::Forget { index: index.to_string() }]);
        self.metastore.registry().update(forget).await
    }

    /// Carries out all actions as one change, or none of them. Indexes to be
    /// removed are deleted after that; until then an alias that takes the
    /// place of one hides it.
    pub async fn change_aliases(&self, actions: Vec<AliasAction>) -> Result<Vec<AliasOutcome>> {
        let mut ready = Vec::with_capacity(actions.len());
        let mut doomed: BTreeSet<String> = BTreeSet::new();
        for mut action in actions {
            let expressions = match &mut action {
                AliasAction::Add { indexes, names, .. } | AliasAction::Remove { indexes, names, .. } => {
                    for name in names {
                        *name = date_name(name, now_ms())?.into_owned();
                    }
                    indexes
                }
                AliasAction::RemoveIndex { indexes } => indexes,
            };
            let expression = std::mem::take(expressions).join(",");
            let (owners, configs) = self.owners(&expression, &action).await?;
            match &action {
                AliasAction::Add { names, alias, .. } => {
                    let new = names.iter().map(|name| (name.clone(), alias.clone())).collect();
                    for manifest in &configs {
                        self.check_aliases(&manifest.config, &new).await?;
                    }
                }
                AliasAction::Remove { .. } => {}
                AliasAction::RemoveIndex { .. } => {
                    doomed.extend(owners.iter().map(|owner| owner.name.clone()));
                }
            }
            ready.push(Ready { action, owners });
        }
        let added = || {
            ready.iter().flat_map(|ready| match &ready.action {
                AliasAction::Add { names, .. } => names.as_slice(),
                _ => &[],
            })
        };
        for name in added() {
            if !doomed.contains(name) && self.is_index(name).await? {
                return Err(same_name(name));
            }
        }
        let mut before = Aliases::default();
        let mut outcomes = Vec::new();
        self.metastore
            .change_names(|aliases, _| {
                before = aliases.clone();
                outcomes = apply(aliases, &ready, &doomed)?;
                Ok(())
            })
            .await?;
        // An index of one of these names may have been created meanwhile.
        // Whoever did looks here after that, so one of the two sees the other.
        for name in added() {
            if !doomed.contains(name) && self.is_index(name).await? {
                self.take_back(&ready, &before).await?;
                return Err(same_name(name));
            }
        }
        for index in &doomed {
            match self.delete_index(index).await {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(outcomes)
    }

    /// The indexes and data streams that an action is about, and for each of
    /// them an index to check filters by. An alias is added to one kind only.
    async fn owners(
        &self,
        expression: &str,
        action: &AliasAction,
    ) -> Result<(Vec<Owner>, Vec<Arc<Manifest>>)> {
        let streams = self.metastore.streams(Duration::ZERO).await?;
        let chosen = match action {
            AliasAction::RemoveIndex { .. } => Vec::new(),
            _ => streams.select(expression, false).0,
        };
        let is_stream = |part: &&str| !chosen.iter().any(|(name, _)| name == part);
        let others: Vec<&str> = expression.split(',').filter(is_stream).collect();
        let expand = Expand { allow_no_indices: !chosen.is_empty(), ..Expand::EXACTLY };
        let mut indexes = match others.is_empty() {
            true => Vec::new(),
            false => self.metastore.find(&others.join(","), &expand, Duration::ZERO).await?,
        };
        for manifest in &indexes {
            let index = &manifest.config.name;
            if let Some((stream, _)) = streams.of(index) {
                return Err(Error::invalid(format!(
                    "The provided expressions [{index}] match a backing index belonging to data stream \
                     [{stream}]. Data stream backing indices don't support aliases."
                )));
            }
        }
        let adds = matches!(action, AliasAction::Add { .. });
        if adds && !chosen.is_empty() && !indexes.is_empty() {
            return Err(Error::invalid(format!(
                "expressions [{expression}] that match with both data streams and regular indices are disallowed"
            )));
        }
        let of_index =
            |index: &Arc<Manifest>| Owner { name: index.config.name.clone(), id: index.uuid.clone() };
        let mut owners: Vec<Owner> = indexes.iter().map(of_index).collect();
        for (name, stream) in chosen {
            if let AliasAction::Add { alias, .. } = action {
                check_alias_of_stream(alias)?;
                indexes.push(self.metastore.refresh(&stream.last().index).await?);
            }
            owners.push(Owner { name: name.to_string(), id: stream.id.clone() });
        }
        Ok((owners, indexes))
    }

    /// Undoes what has been added, leaving other changes made since alone.
    async fn take_back(&self, ready: &[Ready], before: &Aliases) -> Result<()> {
        let mut changes = Vec::new();
        for Ready { action, owners } in ready {
            let AliasAction::Add { names, .. } = action else { continue };
            for Owner { name: index, id: uuid } in owners {
                for name in names {
                    let old = before.of(index, uuid).find(|(known, _)| known == name);
                    let (index, name) = (index.clone(), name.clone());
                    changes.push(match old {
                        Some((_, alias)) => {
                            Change::Add { index, uuid: uuid.clone(), name, alias: alias.clone() }
                        }
                        None => Change::Remove { index, name },
                    });
                }
            }
        }
        self.metastore.change_names(|all, _| all.change(changes.clone())).await
    }
}

fn apply(aliases: &mut Aliases, ready: &[Ready], doomed: &BTreeSet<String>) -> Result<Vec<AliasOutcome>> {
    let (mut changes, mut outcomes) = (Vec::new(), Vec::new());
    for Ready { action, owners } in ready {
        let mut missing = false;
        let (kind, names): (_, &[String]) = match action {
            AliasAction::RemoveIndex { .. } => ("remove_index", &[]),
            AliasAction::Add { names, alias, .. } => {
                for (owner, name) in owners.iter().flat_map(|o| names.iter().map(move |name| (o, name))) {
                    let (index, uuid) = (owner.name.clone(), owner.id.clone());
                    changes.push(Change::Add { index, uuid, name: name.clone(), alias: alias.clone() });
                }
                ("add", names)
            }
            AliasAction::Remove { names, must_exist, .. } => {
                let before = changes.len();
                for Owner { name: index, id } in owners {
                    let known = aliases.of(index, id).map(|(alias, _)| alias);
                    let those =
                        known.filter(|alias| names.iter().any(|name| name == "_all" || matches(name, alias)));
                    changes.extend(
                        those.map(|name| Change::Remove { index: index.clone(), name: name.to_string() }),
                    );
                }
                missing = changes.len() == before;
                if missing && *must_exist {
                    return Err(no_such_aliases(names).into());
                }
                ("remove", names)
            }
        };
        outcomes.push(AliasOutcome {
            action: kind,
            indexes: owners.iter().map(|owner| owner.name.clone()).collect(),
            names: names.to_vec(),
            missing,
        });
    }
    if outcomes.iter().all(|outcome| outcome.missing) {
        let names: Vec<String> = outcomes.iter().flat_map(|outcome| outcome.names.clone()).collect();
        return Err(no_such_aliases(&names).into());
    }
    changes.extend(doomed.iter().map(|index| Change::Forget { index: index.clone() }));
    aliases.change(changes)?;
    Ok(outcomes)
}

/// What a request says about an alias, under any of the names there are for
/// it. `None` if this is no property of an alias.
pub(crate) fn read_property(alias: &mut Alias, key: &str, value: &Value) -> Option<Result<()>> {
    let text = |value: &Value| match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Number(number) => Ok(Some(number.to_string())),
        Value::Bool(_) | Value::Array(_) | Value::Object(_) => {
            let token = match value {
                Value::Array(_) => "START_ARRAY",
                Value::Object(_) => "START_OBJECT",
                _ => "VALUE_BOOLEAN",
            };
            Err(Error::invalid(format!("[{key}] of an alias must be text: Unexpected token [{token}]")))
        }
    };
    let flag = |value: &Value| match value {
        Value::Null => Ok(None),
        Value::Bool(flag) => Ok(Some(*flag)),
        Value::String(flag) if flag == "true" || flag == "false" => Ok(Some(flag == "true")),
        other => Err(Error::invalid(format!("[{key}] must be true or false, not {other}"))),
    };
    let read = match key {
        "filter" => match value {
            Value::Null => Ok(()),
            Value::Object(filter) if filter.is_empty() => Ok(()),
            Value::Object(_) => {
                alias.filter = Some(value.clone());
                Ok(())
            }
            other => Err(Error::invalid(format!("[filter] of an alias must be an object, not {other}"))),
        },
        // The more special ones count wherever they stand.
        "routing" => text(value).map(|routing| {
            alias.index_routing = alias.index_routing.take().or_else(|| routing.clone());
            alias.search_routing = alias.search_routing.take().or(routing);
        }),
        "index_routing" | "indexRouting" | "index-routing" => {
            text(value).map(|routing| alias.index_routing = routing)
        }
        "search_routing" | "searchRouting" | "search-routing" => {
            text(value).map(|routing| alias.search_routing = routing)
        }
        "is_write_index" => flag(value).map(|flag| alias.is_write_index = flag),
        // Not to be hidden is what an alias is anyway, and not kept.
        "is_hidden" => flag(value).map(|flag| alias.is_hidden = flag.filter(|hidden| *hidden)),
        _ => return None,
    };
    Some(read)
}
