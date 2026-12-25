//! Settings and mappings that a data stream has itself. Its next indexes get
//! them over what the template says. Some settings are also given to indexes
//! that are there already, mappings never.

use std::sync::Arc;

use futures::StreamExt;
use ruskdb_common::{Error, IndexConfig, Result, StoredScripts, java_text};
use ruskdb_metastore::streams::no_such_stream;
use ruskdb_metastore::{Backing, Own, Stream, Streams};
use serde_json::{Map, Value, json};

use super::{adopt, prepare, template_of};
use crate::Node;
use crate::api::describe;
use crate::api::settings::Update;
use crate::templates::{Content, Design, Templates};

/// Which indexes take on a setting of their stream, besides those to come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    None,
    /// The one that takes new documents.
    Last,
    All,
}

/// The settings a stream can have, by their full names.
const SETTINGS: &[(&str, Reach)] = &[
    ("index.lifecycle.name", Reach::All),
    ("index.lifecycle.prefer_ilm", Reach::All),
    ("index.number_of_replicas", Reach::Last),
    ("index.number_of_shards", Reach::None),
    ("index.refresh_interval", Reach::All),
];

/// Indexes of a stream that are changed at the same time.
pub(super) const AT_ONCE: usize = 8;

pub(crate) fn reach(setting: &str) -> Option<Reach> {
    SETTINGS.iter().find(|(name, _)| *name == setting).map(|(_, reach)| *reach)
}

/// What a stream says itself, and what its next index would be like.
pub(crate) struct Outlook {
    pub own: Own,
    pub next: IndexConfig,
}

/// An index of a stream as the template and the stream have it.
pub(super) fn design(templates: &Templates, stream: &str, index: &str, own: &Own) -> Result<Design> {
    let mut design = templates.compose(index, template_of(templates, stream)?)?;
    add_own(&mut design, own)?;
    Ok(design)
}

/// Puts what a stream says itself over what its template does.
pub(crate) fn add_own(design: &mut Design, own: &Own) -> Result<()> {
    let settings = (!own.settings.is_empty()).then(|| json!(own.settings));
    design.add(&Content { settings, mappings: own.mappings.clone(), ..Content::default() })
}

/// What the next index of a stream is going to be like, if there can be one.
pub(crate) fn next_config(templates: &Templates, stream: &str, own: &Own) -> Option<IndexConfig> {
    design(templates, stream, stream, own).ok().map(|design| design.config)
}

impl Node {
    /// Fails if no index could be made like that.
    pub(crate) fn outlook(
        &self,
        templates: &Templates,
        stream: &str,
        own: &Own,
        scripts: &Arc<StoredScripts>,
    ) -> Result<Outlook> {
        let mut design = design(templates, stream, stream, own)?;
        // That it is hidden goes without saying.
        let settings = design.config.settings.clone();
        adopt(&mut design.config)?;
        prepare(&mut design.config, None)?;
        self.check_design(&design, scripts)?;
        Ok(Outlook { own: own.clone(), next: IndexConfig { settings, ..design.config } })
    }

    /// What the next index of a stream will be like.
    pub(crate) async fn next_index_of(&self, name: &str) -> Result<IndexConfig> {
        let own = self.stream(name).await?.own;
        Ok(design(&*self.templates().await?, name, name, &own)?.config)
    }

    /// Changes what a stream says itself, or with `dry_run` only finds out
    /// what that would lead to.
    async fn change_own(
        &self,
        name: &str,
        change: impl Fn(&mut Own),
        dry_run: bool,
    ) -> Result<(Stream, Outlook)> {
        let (templates, scripts) = tokio::try_join!(self.templates(), self.stored_scripts())?;
        let edit = |streams: &mut Streams| {
            let mut stream = streams.get(name).cloned().ok_or_else(|| no_such_stream(name))?;
            change(&mut stream.own);
            let outlook = self.outlook(&templates, name, &stream.own, &scripts)?;
            streams.change(name, |known| known.own = stream.own.clone())?;
            Ok((stream, outlook))
        };
        match dry_run {
            true => edit(&mut (*self.metastore.streams(std::time::Duration::ZERO).await?).clone()),
            false => self.metastore.registry().update(edit).await,
        }
    }

    /// Changes settings, given by their full names; `null` takes one back.
    /// Also returns which indexes of the stream could not take them on, and
    /// why.
    pub(crate) async fn change_stream_settings(
        &self,
        name: &str,
        given: &Map<String, Value>,
        dry_run: bool,
    ) -> Result<(Outlook, Vec<(String, String)>)> {
        let mut refused: Vec<&str> =
            given.keys().map(String::as_str).filter(|setting| reach(setting).is_none()).collect();
        if !refused.is_empty() {
            refused.sort_unstable();
            return Err(Error::invalid(format!(
                "Cannot set the following settings on a data stream: [{}]",
                refused.join(",")
            )));
        }
        let change = |own: &mut Own| {
            for (setting, value) in given {
                match value {
                    Value::Null => own.settings.remove(setting),
                    value => own.settings.insert(setting.clone(), java_text(value).to_string()),
                };
            }
        };
        let (stream, outlook) = self.change_own(name, change, dry_run).await?;
        // The registry comes first: an index that is created from now on has
        // them already.
        let changes = stream.indexes.iter().map(|backing| {
            let is_last = backing == stream.last();
            let concerned = given.keys().filter(|setting| match reach(setting) {
                Some(Reach::All) => true,
                Some(Reach::Last) => is_last,
                _ => false,
            });
            // One that is taken back is again what the template says.
            let value = |setting: &str| {
                let short = setting.strip_prefix("index.").unwrap_or(setting);
                outlook.next.settings.get(short).cloned().unwrap_or(Value::Null)
            };
            let settings: Map<_, _> = concerned.map(|name| (name.clone(), value(name))).collect();
            self.change_backing(backing.clone(), Update::of(&settings.into()), dry_run)
        });
        let changes = futures::stream::iter(changes.collect::<Vec<_>>()).buffered(AT_ONCE);
        let results: Vec<Result<()>> = changes.collect().await;
        let failed = stream.indexes.iter().zip(results).filter_map(|(backing, result)| {
            result.err().map(|error| (backing.index.clone(), describe(&error).reason))
        });
        let failed = failed.collect();
        Ok((outlook, failed))
    }

    async fn change_backing(&self, backing: Backing, update: Option<Update>, dry_run: bool) -> Result<()> {
        let Some(update) = update else { return Ok(()) };
        let manifest = self.metastore.refresh(&backing.index).await?;
        if manifest.uuid != backing.uuid {
            return Err(Error::NotFound(format!("index [{}]", backing.index)));
        }
        update.check(std::slice::from_ref(&manifest), false)?;
        if !dry_run {
            self.reconfigure(&manifest, |config| update.make(config, false)).await?;
        }
        Ok(())
    }

    /// Replaces the mappings a stream has itself.
    pub(crate) async fn change_stream_mappings(
        &self,
        name: &str,
        mappings: Option<&Value>,
        dry_run: bool,
    ) -> Result<Outlook> {
        let change = |own: &mut Own| own.mappings = mappings.cloned();
        Ok(self.change_own(name, change, dry_run).await?.1)
    }
}
