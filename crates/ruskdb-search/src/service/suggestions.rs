//! Suggestions for the words of a request.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use futures::{StreamExt, TryStreamExt};
use ruskdb_common::{Error, Result};
use tantivy::Searcher;

use super::failures::Stop;
use super::{OpenSplit, Part, QueryContext, SearchService, join_err};
use crate::suggesters::{SuggestRequest, Suggested};

impl SearchService {
    /// What an index suggests, and the splits with documents that belong to
    /// it. This reads the words of its fields in every split, but no
    /// documents.
    pub(super) async fn suggested(
        &self,
        part: &Part,
        ctx: &Arc<QueryContext>,
        request: &SuggestRequest,
    ) -> Result<(Suggested, HashMap<usize, OpenSplit>), Stop> {
        let Part { manifest, filter, .. } = part;
        let index = manifest.config.name.as_str();
        if filter.is_some() {
            // They come from all documents, also those it hides.
            return Err(Error::invalid(format!(
                "[{index}] is searched through an alias with a filter, which suggestions cannot respect"
            ))
            .into());
        }
        let planned = request.plan(&ctx.builder)?;
        let opened = AtomicUsize::new(0);
        let mapper = ctx.builder.mapper();
        let open: Vec<_> =
            manifest.splits.iter().map(|split| self.reader(index, split, mapper, &opened)).collect();
        let concurrency = self.inner.config.split_concurrency.max(1);
        let open: Vec<OpenSplit> = futures::stream::iter(open).buffered(concurrency).try_collect().await?;
        let (_core, _fetch);
        match open.iter().all(|split| split.directory.is_local()) {
            true => _core = self.inner.cores.turn().await.map_err(Error::internal)?,
            false => _fetch = self.remote_turn().await?,
        }
        let pool = self.inner.io_pool.clone();
        let run = move || {
            let searchers: Vec<Searcher> = open.iter().map(|split| split.searcher.clone()).collect();
            let suggested = planned.run(&searchers, &pool)?;
            let splits = suggested.splits().map(|number| (number, open[number].clone())).collect();
            Ok::<_, Error>((suggested, splits))
        };
        Ok(tokio::task::spawn_blocking(run).await.map_err(join_err)??)
    }
}
