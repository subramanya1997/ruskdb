//! Changing aliases, and creating indexes that have some from the start.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{Error, IndexConfig, Problem, Result};
use ruskdb_metastore::aliases::{Change, invalid_alias, validate_alias_name};
use ruskdb_metastore::names::{date_name, matches};
use ruskdb_metastore::{Alias, Aliases, Expand, Manifest, now_ms};
use serde_json::Value;

use crate::Node;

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

/// An action with its indexes looked up.
struct Ready {
    action: AliasAction,
    indexes: Vec<Arc<Manifest>>,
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
    pub(crate) fn check_aliases(
        &self,
        config: &IndexConfig,
        aliases: &BTreeMap<String, Alias>,
    ) -> Result<()> {
        for (name, alias) in aliases {
            validate_alias_name(name)?;
            let Some(filter) = &alias.filter else { continue };
            if filter.to_string().len() > MAX_FILTER_BYTES {
                let most = MAX_FILTER_BYTES >> 10;
                return Err(Error::invalid(format!(
                    "the filter of alias [{name}] is larger than {most} KiB"
                )));
            }
            self.search.check_query(config, filter).map_err(|cause| {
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

    /// Whether this is an alias of some index right now.
    pub(crate) async fn is_alias(&self, name: &str) -> Result<bool> {
        let aliases = self.metastore.aliases(Duration::ZERO).await?;
        for member in aliases.members(name) {
            match self.metastore.manifest(&member.index, Duration::ZERO).await {
                Ok(manifest) if manifest.uuid == member.uuid => return Ok(true),
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// Gives an index that has just been created its aliases, and makes sure
    /// that its name has not become one. If either fails it is deleted.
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
                let edit = |all: &mut Aliases| all.change(aliases.iter().map(add));
                self.metastore.registry().update(edit).await?;
                for alias in aliases.keys() {
                    if self.is_index(alias).await? {
                        return Err(same_name(alias));
                    }
                }
            }
            if self.is_alias(index).await? {
                return Err(is_an_alias(index));
            }
            Ok(())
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
            let indexes = self.metastore.find(&expression, &Expand::EXACTLY, Duration::ZERO).await?;
            match &action {
                AliasAction::Add { names, alias, .. } => {
                    let new = names.iter().map(|name| (name.clone(), alias.clone())).collect();
                    for manifest in &indexes {
                        self.check_aliases(&manifest.config, &new)?;
                    }
                }
                AliasAction::Remove { .. } => {}
                AliasAction::RemoveIndex { .. } => {
                    doomed.extend(indexes.iter().map(|manifest| manifest.config.name.clone()));
                }
            }
            ready.push(Ready { action, indexes });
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
            .registry()
            .update(|aliases: &mut Aliases| {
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

    /// Undoes what has been added, leaving other changes made since alone.
    async fn take_back(&self, ready: &[Ready], before: &Aliases) -> Result<()> {
        let mut changes = Vec::new();
        for Ready { action, indexes } in ready {
            let AliasAction::Add { names, .. } = action else { continue };
            for manifest in indexes {
                let (index, uuid) = (&manifest.config.name, &manifest.uuid);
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
        self.metastore.registry().update(|all: &mut Aliases| all.change(changes.clone())).await
    }
}

fn apply(aliases: &mut Aliases, ready: &[Ready], doomed: &BTreeSet<String>) -> Result<Vec<AliasOutcome>> {
    let (mut changes, mut outcomes) = (Vec::new(), Vec::new());
    for Ready { action, indexes } in ready {
        let mut missing = false;
        let (kind, names): (_, &[String]) = match action {
            AliasAction::RemoveIndex { .. } => ("remove_index", &[]),
            AliasAction::Add { names, alias, .. } => {
                for (manifest, name) in indexes.iter().flat_map(|m| names.iter().map(move |name| (m, name))) {
                    let (index, uuid) = (manifest.config.name.clone(), manifest.uuid.clone());
                    changes.push(Change::Add { index, uuid, name: name.clone(), alias: alias.clone() });
                }
                ("add", names)
            }
            AliasAction::Remove { names, must_exist, .. } => {
                let before = changes.len();
                for manifest in indexes {
                    let index = &manifest.config.name;
                    let known = aliases.of(index, &manifest.uuid).map(|(alias, _)| alias);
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
            indexes: indexes.iter().map(|manifest| manifest.config.name.clone()).collect(),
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
