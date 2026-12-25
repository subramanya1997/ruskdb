//! Changing indexes that are there: their mappings, settings and blocks, and
//! whether they are open.

use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{Error, IndexConfig, Mapping, Result};
use ruskdb_metastore::{Access, Expand, Manifest};
use ruskdb_split::DocMapper;
use serde_json::Value;

use crate::Node;
use crate::api::settings::Update;
use crate::synonyms::Trouble;
use crate::warnings::{DYNAMIC_TEMPLATES, about_doubles};

/// What can be forbidden by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    Metadata,
    Read,
    ReadOnly,
    Write,
}

impl Block {
    fn setting(self) -> &'static str {
        match self {
            Self::Metadata => "blocks.metadata",
            Self::Read => "blocks.read",
            Self::ReadOnly => "blocks.read_only",
            Self::Write => "blocks.write",
        }
    }
}

impl Node {
    /// Changes the configuration of one index. Returns whether there was
    /// anything to change.
    pub(crate) async fn reconfigure(
        &self,
        known: &Manifest,
        edit: impl Fn(&mut IndexConfig) -> Result<()>,
    ) -> Result<bool> {
        let mut changed = false;
        let committed = self.metastore.commit(&known.config.name, |manifest| {
            if manifest.uuid != known.uuid {
                return Err(Error::NotFound(format!("index [{}]", known.config.name)));
            }
            let before = manifest.config.clone();
            edit(&mut manifest.config)?;
            changed = manifest.config != before;
            if !changed {
                return Err(Error::Conflict(String::new()));
            }
            // Refused before it is there to stay.
            let config = &manifest.config;
            if config.mapping == before.mapping && config.analysis == before.analysis {
                return DocMapper::new(config).map(|_| ());
            }
            // An index may be from before this was refused.
            if DocMapper::check_analyzers(&before).is_ok() {
                DocMapper::check_analyzers(config)?;
            }
            match config.mapping == before.mapping {
                true => DocMapper::new(config).map(|_| ()),
                false => DocMapper::check(config),
            }
        });
        match committed.await {
            Err(Error::Conflict(_)) if !changed => Ok(false),
            result => result.map(|_| true),
        }
    }

    /// The indexes to change, as they are right now.
    async fn to_change(&self, expression: &str, expand: &Expand) -> Result<Vec<Arc<Manifest>>> {
        self.metastore.find(expression, expand, Duration::ZERO).await
    }

    /// Adds to the mappings of indexes what `request` says. All of them are
    /// looked at before the first one is changed.
    pub async fn grow_mapping(&self, expression: &str, expand: &Expand, request: &Value) -> Result<()> {
        let grow = |config: &mut IndexConfig| {
            let new = Mapping::from_request_for(request, &config.mapping)?;
            config.grow(&new).map(|_| new)
        };
        let indexes = self.to_change(expression, expand).await?;
        let mut templates = None;
        for index in &indexes {
            index.check(Access::ChangeMetadata)?;
            templates = grow(&mut index.config.clone())?.options.remove(DYNAMIC_TEMPLATES);
        }
        for index in &indexes {
            self.reconfigure(index, |config| grow(config).map(drop)).await?;
            about_doubles(templates.as_ref(), &format!("index [{}]", index.config.name));
        }
        Ok(())
    }

    /// Changes settings of indexes. All of them are looked at before the
    /// first one is changed. With `preserve`, what an index says already
    /// stands; with `reopen`, an open index is treated like a closed one.
    pub(crate) async fn update_settings(
        &self,
        expression: &str,
        expand: &Expand,
        update: &Update,
        (preserve, reopen): (bool, bool),
    ) -> Result<()> {
        let indexes = self.to_change(expression, expand).await?;
        update.check(&indexes, reopen)?;
        for index in &indexes {
            let edit = |config: &mut IndexConfig| update.make(config, preserve);
            match reopen && !index.config.closed {
                true => self.repin(index, None, Trouble::Stops, edit).await?,
                false => self.reconfigure(index, edit).await?,
            };
        }
        Ok(())
    }

    /// Opens or closes indexes. Returns those that were not like that yet.
    /// One that is opened searches with the newest synonyms, and may turn out
    /// not to be usable with them.
    pub async fn set_closed(&self, expression: &str, expand: &Expand, closed: bool) -> Result<Vec<String>> {
        let mut changed = Vec::new();
        for index in self.to_change(expression, expand).await? {
            let edit = |config: &mut IndexConfig| {
                config.closed = closed;
                Ok(())
            };
            let done = match index.config.closed && !closed {
                true => self.repin(&index, None, Trouble::Stops, edit).await?,
                false => self.reconfigure(&index, edit).await?,
            };
            if done {
                changed.push(index.config.name.clone());
            }
        }
        Ok(changed)
    }

    /// Adds a block to indexes, or lifts it. Returns all of them with whether
    /// that changed anything. No write that was under way gets past a block
    /// once this has returned: it would have to be committed on a manifest
    /// without the block.
    pub async fn set_block(
        &self,
        expression: &str,
        expand: &Expand,
        block: Block,
        blocked: bool,
    ) -> Result<Vec<(String, bool)>> {
        let indexes = self.to_change(expression, expand).await?;
        if blocked {
            let streams = self.metastore.streams(Duration::ZERO).await?;
            let writes =
                |index: &&str| streams.of(index).is_some_and(|(_, stream)| stream.last().index == *index);
            let names = indexes.iter().map(|index| index.config.name.as_str());
            let last: Vec<&str> = names.filter(writes).collect();
            if !last.is_empty() {
                let last = last.join(",");
                return Err(Error::invalid(format!(
                    "cannot add a block to the following data stream write indices [{last}]"
                )));
            }
        }
        let mut out = Vec::new();
        for index in indexes {
            let edit = |config: &mut IndexConfig| {
                match blocked {
                    true => config.settings.insert(block.setting().into(), "true".into()),
                    false => config.settings.remove(block.setting()),
                };
                Ok(())
            };
            let changed = self.reconfigure(&index, edit).await?;
            out.push((index.config.name.clone(), changed));
        }
        Ok(out)
    }
}
