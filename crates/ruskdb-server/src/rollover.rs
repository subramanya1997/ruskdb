//! Going on with a new index under the same alias, once the old one has
//! become large or old enough.

use std::collections::BTreeMap;
use std::time::Duration;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::aliases::{Aliases, Change};
use ruskdb_metastore::names::date_name;
use ruskdb_metastore::{Access, Manifest, Row, Streams, now_ms};

use crate::Node;
use crate::aliases::is_an_alias;
use crate::api::settings::provided_name;
use crate::node::check_not_console;
use crate::streams::name_today;
use crate::templates::Content;
use crate::units::{size_text, time_text};

/// What a condition looks at. An index is one shard, so conditions on the
/// largest shard are about the whole index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    Age,
    Docs,
    Size,
    ShardDocs,
    ShardSize,
}

/// `max_docs: 100`, for instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Condition {
    pub measure: Measure,
    /// Whether this one must be met (`min_`), rather than at least one of its
    /// kind (`max_`).
    pub required: bool,
    /// A number of documents, bytes, or nanoseconds.
    pub limit: u128,
}

impl Condition {
    fn is_met(&self, manifest: &Manifest, now: u64) -> bool {
        let is = match self.measure {
            Measure::Age => u128::from(now.saturating_sub(manifest.config.created_at_ms)) * 1_000_000,
            Measure::Docs | Measure::ShardDocs => manifest.num_docs().into(),
            Measure::Size | Measure::ShardSize => manifest.size_bytes().into(),
        };
        is >= self.limit
    }

    fn describe(&self) -> String {
        let limit = match self.measure {
            Measure::Age => time_text(self.limit),
            Measure::Docs | Measure::ShardDocs => self.limit.to_string(),
            Measure::Size | Measure::ShardSize => size_text(u64::try_from(self.limit).unwrap_or(u64::MAX)),
        };
        let kind = if self.required { "min" } else { "max" };
        format!("[{kind}_{}: {limit}]", self.measure.name())
    }
}

impl Measure {
    pub const ALL: [Self; 5] = [Self::Age, Self::Docs, Self::Size, Self::ShardDocs, Self::ShardSize];

    pub fn name(self) -> &'static str {
        match self {
            Self::Age => "age",
            Self::Docs => "docs",
            Self::Size => "size",
            Self::ShardDocs => "primary_shard_docs",
            Self::ShardSize => "primary_shard_size",
        }
    }
}

/// What rolling over came to, or would.
#[derive(Debug)]
pub struct RolledOver {
    /// There is none before the first failure of a data stream.
    pub old: Option<String>,
    pub new: String,
    pub done: bool,
    /// It will be done when the next document is written.
    pub postponed: bool,
    /// Whether each condition was met.
    pub conditions: BTreeMap<String, bool>,
}

/// Whether the conditions together say that it is time, and which are met.
fn judge(conditions: &[Condition], old: &Manifest) -> (bool, BTreeMap<String, bool>) {
    judge_at(conditions, old, now_ms())
}

pub(crate) fn judge_at(conditions: &[Condition], old: &Manifest, now: u64) -> (bool, BTreeMap<String, bool>) {
    let met = |condition: &Condition| condition.is_met(old, now);
    let (required, sufficient): (Vec<&Condition>, Vec<&Condition>) =
        conditions.iter().partition(|condition| condition.required);
    let is_time = required.iter().all(|condition| met(condition))
        && (conditions.is_empty() || sufficient.iter().any(|condition| met(condition)));
    (is_time, conditions.iter().map(|condition| (condition.describe(), met(condition))).collect())
}

/// The name after `logs-000007`, which may be one with a date in it.
fn next_name(name: &str, resolved: &str) -> Result<String> {
    let refuse = || Error::invalid(format!("index name [{resolved}] does not match pattern '^.*-\\d+$'"));
    let (inner, end) = match name.strip_suffix('>') {
        Some(inner) if name.starts_with('<') => (inner, ">"),
        _ => (name, ""),
    };
    let (stem, number) = inner.rsplit_once('-').ok_or_else(refuse)?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(refuse());
    }
    let next = number.parse::<u64>().ok().and_then(|number| number.checked_add(1)).ok_or_else(refuse)?;
    Ok(format!("{stem}-{next:06}{end}"))
}

impl Node {
    /// Has a data stream go on with a new index if the conditions are met, or
    /// there are none, or with `lazy` when the next document arrives.
    pub async fn roll_over_stream(
        &self,
        name: &str,
        row: Row,
        conditions: &[Condition],
        lazy: bool,
        dry_run: bool,
    ) -> Result<RolledOver> {
        let stream = self.stream(name).await?;
        let (is_time, conditions, old) = match stream.row(row).last() {
            Some(last) => {
                let old = self.metastore.refresh(&last.index).await?;
                old.check(Access::ReadMetadata)?;
                let (is_time, conditions) = judge(conditions, &old);
                (is_time, conditions, Some(last.index.clone()))
            }
            None if !conditions.is_empty() => {
                let reason =
                    "Rolling over/initializing an empty failure store is only supported without conditions.";
                return Err(Problem::new(500, "illegal_state_exception", reason).into());
            }
            None => (true, BTreeMap::new(), None),
        };
        let mut outcome = RolledOver {
            old,
            new: name_today(name, row, stream.generation + 1)?,
            done: is_time && !lazy && !dry_run,
            postponed: lazy && !dry_run,
            conditions,
        };
        if outcome.postponed {
            let edit = |streams: &mut Streams| {
                streams.change(name, |stream| match row {
                    Row::Data => stream.rollover_on_write = true,
                    Row::Failures => stream.failures.rollover_on_write = true,
                })
            };
            self.metastore.registry().update(edit).await?;
        }
        if outcome.done {
            outcome.new = self.move_on(name, row, &stream).await?;
        }
        Ok(outcome)
    }

    /// Creates the next index of an alias if the conditions are met, or there
    /// are none, and has the alias stand for that one: alone, or for writing
    /// if its write index has been named explicitly.
    pub async fn roll_over(
        &self,
        alias: &str,
        name: Option<&str>,
        request: &Content,
        conditions: &[Condition],
        dry_run: bool,
    ) -> Result<RolledOver> {
        let (old, explicit) = self.to_roll_over(alias).await?;
        old.check(Access::ReadMetadata)?;
        let given = match name {
            Some(name) => name.to_string(),
            None => next_name(provided_name(&old.config), &old.config.name)?,
        };
        let new = date_name(&given, now_ms())?.into_owned();
        self.check_name_is_free(&new).await?;

        let (is_time, conditions) = judge(conditions, &old);
        let outcome = RolledOver {
            old: Some(old.config.name.clone()),
            new,
            done: is_time && !dry_run,
            postponed: false,
            conditions,
        };
        if outcome.done {
            self.go_on_with(alias, &old, explicit, &given, request).await?;
            tracing::info!(alias, old = outcome.old.as_deref(), new = outcome.new, "rolled over");
        }
        Ok(outcome)
    }

    /// The index an alias writes to, and whether the alias says so itself.
    async fn to_roll_over(&self, alias: &str) -> Result<(std::sync::Arc<Manifest>, bool)> {
        let name = date_name(alias, now_ms())?;
        if !self.is_alias(&name).await? {
            // Something that could not be the name of an index is none.
            if self.is_index(&name).await? {
                let reason =
                    "rollover target is a [concrete index] but one of [alias,data_stream] was expected";
                return Err(Error::invalid(reason));
            }
            let reason = format!("rollover target [{name}] does not exist");
            return Err(Problem::new(404, "resource_not_found_exception", reason).into());
        }
        let no_target =
            || Error::invalid(format!("rollover target [{name}] does not point to a write index"));
        let to = self.metastore.index_to_write(&name, true, Duration::ZERO).await.map_err(|_| no_target())?;
        if to.within.is_some() {
            return Err(no_target());
        }
        let index = to.index;
        let old = self.metastore.refresh(&index).await?;
        let aliases = self.metastore.aliases(Duration::ZERO).await?;
        let explicit = aliases
            .of(&index, &old.uuid)
            .any(|(known, alias)| known == name && alias.is_write_index == Some(true));
        Ok((old, explicit))
    }

    async fn check_name_is_free(&self, name: &str) -> Result<()> {
        ruskdb_common::validate_index_name(name)?;
        check_not_console(name)?;
        if self.is_index(name).await? {
            return Err(Error::AlreadyExists(format!("index [{name}]")));
        }
        if self.is_alias(name).await? {
            return Err(is_an_alias(name));
        }
        self.check_not_a_stream(name).await
    }

    async fn go_on_with(
        &self,
        alias: &str,
        old: &Manifest,
        explicit: bool,
        name: &str,
        request: &Content,
    ) -> Result<()> {
        let alias = date_name(alias, now_ms())?;
        let mut design = self.design(name, request).await?;
        // Not before the old index has given it up.
        let wanted = design.aliases.remove(&*alias);
        let new = self.create_index_with(design.config, design.aliases).await?;
        let pass_on = |all: &mut Aliases, _: &mut Streams| {
            let known = all.of(&old.config.name, &old.uuid).find(|(name, _)| *name == alias);
            let is_same = |now: &Option<bool>| (*now == Some(true)) == explicit;
            let Some(before) = known.map(|(_, known)| known).filter(|known| is_same(&known.is_write_index))
            else {
                let reason = format!("alias [{alias}] has been changed while it was rolled over");
                return Err(Error::Conflict(reason));
            };
            // What it hides, it goes on hiding.
            let mut next = wanted.clone().unwrap_or_else(|| before.clone());
            next.is_write_index = explicit.then_some(true);
            next.is_hidden = next.is_hidden.or(before.is_hidden);
            let mut last = before.clone();
            last.is_write_index = Some(false);
            let index = || old.config.name.clone();
            let release = match explicit {
                true => Change::Add {
                    index: index(),
                    uuid: old.uuid.clone(),
                    name: alias.to_string(),
                    alias: last,
                },
                false => Change::Remove { index: index(), name: alias.to_string() },
            };
            let take = Change::Add {
                index: new.config.name.clone(),
                uuid: new.uuid.clone(),
                name: alias.to_string(),
                alias: next,
            };
            all.change([release, take])
        };
        let Err(error) = self.metastore.change_names(pass_on).await else { return Ok(()) };
        if let Err(undo) = self.delete_index_regardless(&new.config.name).await {
            tracing::warn!(index = new.config.name, error = %undo, "could not delete an index that was not used");
        }
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_count_on() {
        for (name, next) in [
            ("logs-1", "logs-000002"),
            ("logs-000009", "logs-000010"),
            ("a-b-9999999", "a-b-10000000"),
            ("<logs-{now/d}-000001>", "<logs-{now/d}-000002>"),
        ] {
            assert_eq!(next_name(name, name).unwrap(), next);
        }
        for name in ["logs", "logs-", "logs-1a", "logs-+1", "1", "logs-18446744073709551615", ""] {
            assert!(next_name(name, name).is_err(), "{name}");
        }
    }
}
