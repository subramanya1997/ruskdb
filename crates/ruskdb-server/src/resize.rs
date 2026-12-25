//! Copies of an index: `_clone`, `_shrink` and `_split`.
//!
//! The last two exist to change the number of shards. An index is one shard
//! here, whatever number it has been given, so all three make the same copy
//! and differ in which numbers they accept.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ruskdb_common::{Error, IndexConfig, IndexMode, Problem, Result};
use ruskdb_metastore::aliases::Alias;
use ruskdb_metastore::{Access, Manifest};
use serde_json::Value;

use crate::Node;
use crate::api::settings::Update;
use crate::node::check_not_console;

/// Below the grace after which files that belong to nothing are swept away.
const COPIED_WITHIN: Duration = Duration::from_secs(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resize {
    Clone,
    Shrink,
    Split,
}

impl Resize {
    /// The number of shards the copy is said to have, given that of the
    /// source and the one asked for.
    fn shards(self, source: u64, wanted: Option<u64>) -> Result<u64> {
        let refuse = |why: String| Err(Error::invalid(why));
        match (self, wanted) {
            (Self::Clone, None) => Ok(source),
            (Self::Clone, Some(wanted)) if wanted == source => Ok(source),
            (Self::Clone, Some(wanted)) => refuse(format!(
                "the number of target shards ({wanted}) must be the same as the number of source shards \
                 ({source})"
            )),
            (Self::Shrink, _) if source == 1 => refuse("can't shrink an index with only one shard".into()),
            (Self::Shrink, wanted) => match wanted.unwrap_or(1) {
                0 => refuse("the number of target shards must be at least 1".into()),
                wanted if wanted >= source => refuse(format!(
                    "the number of target shards [{wanted}] must be less that the number of source shards \
                     [{source}]"
                )),
                wanted if !source.is_multiple_of(wanted) => {
                    refuse(format!("the number of source shards [{source}] must be a multiple of [{wanted}]"))
                }
                wanted => Ok(wanted),
            },
            (Self::Split, None) => {
                let reason = "Validation Failed: 1: index.number_of_shards is required for split operations;";
                Err(Problem::bad("action_request_validation_exception", reason).into())
            }
            (Self::Split, Some(wanted)) if wanted < source => refuse(format!(
                "the number of source shards [{source}] must be less that the number of target shards \
                 [{wanted}]"
            )),
            (Self::Split, Some(wanted)) if !wanted.is_multiple_of(source) => {
                refuse(format!("the number of source shards [{source}] must be a factor of [{wanted}]"))
            }
            (Self::Split, Some(wanted)) => Ok(wanted),
        }
    }
}

impl Node {
    /// Makes an index with the documents, mappings and settings of another.
    /// The source must not accept writes, so that it is clear what it holds.
    pub(crate) async fn resize(
        &self,
        how: Resize,
        source: &str,
        target: &str,
        settings: &Value,
        aliases: BTreeMap<String, Alias>,
    ) -> Result<Arc<Manifest>> {
        let source = self.metastore.refresh(source).await?;
        source.check(Access::ReadMetadata)?;
        source.check(Access::Read)?;
        let mut config = resized(&source.config, how, target, settings)?;
        let streams = self.metastore.streams(Duration::ZERO).await?;
        if let Some((stream, about)) = streams.of(&source.config.name)
            && about.last().index == source.config.name
        {
            let index = &source.config.name;
            return Err(Error::invalid(format!(
                "cannot resize the write index [{index}] for data stream [{stream}]"
            )));
        }
        if how == Resize::Split && source.config.mode() == IndexMode::TimeSeries {
            return Err(Error::invalid(format!(
                "index-split is not supported because the destination index [{}] is in time_series mode",
                source.config.name
            )));
        }
        ruskdb_split::check_shards(&config)?;
        if source.check(Access::Write).is_ok() {
            let name = &source.config.name;
            let reason =
                format!("index {name} must be read-only to resize index. use \"index.blocks.write=true\"");
            return Err(Problem::new(500, "illegal_state_exception", reason).into());
        }
        check_not_console(target)?;
        ruskdb_split::DocMapper::new(&config)?;
        self.check_aliases(&config, &aliases).await?;
        self.pin_synonyms(&mut config).await?;
        // Seen through even if the caller goes away, so that nothing is left
        // lying about.
        let node = self.clone();
        let making = tokio::spawn(async move {
            let manifest = node.metastore.clone_index(&source, config, COPIED_WITHIN).await?;
            let manifest = node.catch_up(manifest).await?;
            node.settle_aliases(&manifest, &aliases).await?;
            tracing::info!(index = %manifest.config.name, source = %source.config.name, "index copied");
            Ok(manifest)
        });
        making.await.map_err(Error::internal)?
    }
}

fn resized(source: &IndexConfig, how: Resize, target: &str, settings: &Value) -> Result<IndexConfig> {
    let shards = |config: &IndexConfig| {
        config
            .settings
            .get("number_of_shards")
            .and_then(|number| ruskdb_common::java_text(number).parse().ok())
    };
    let given = shards(source).unwrap_or(1);
    let mut config = IndexConfig { name: target.to_string(), ..source.clone() };
    for own in ["number_of_shards", "number_of_replicas", "provided_name"] {
        config.settings.remove(own);
    }
    if let Some(update) = Update::of(settings) {
        update.check_for_copy()?;
        update.make(&mut config, false)?;
    }
    let shards = how.shards(given, shards(&config))?;
    config.settings.insert("number_of_shards".into(), shards.to_string().into());
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_of_shards() {
        use Resize::{Clone, Shrink, Split};
        for (how, source, wanted, shards) in [
            (Clone, 3, None, Some(3)),
            (Clone, 3, Some(3), Some(3)),
            (Clone, 3, Some(6), None),
            (Shrink, 4, None, Some(1)),
            (Shrink, 4, Some(2), Some(2)),
            (Shrink, 4, Some(3), None),
            (Shrink, 4, Some(4), None),
            (Shrink, 4, Some(0), None),
            (Shrink, 1, None, None),
            (Split, 2, None, None),
            (Split, 2, Some(4), Some(4)),
            (Split, 2, Some(5), None),
            (Split, 2, Some(1), None),
        ] {
            assert_eq!(how.shards(source, wanted).ok(), shards, "{how:?} {source} {wanted:?}");
        }
    }
}
