//! Scores that go by all indexes of a search together, as they do with
//! `dfs_query_then_fetch`.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use ruskdb_common::{Error, Result};
use tokio::sync::OnceCell;

use super::gather::{filtered, half_way, overlaps};
use super::{Moment, Part, SearchService};
use crate::request::SearchRequest;
use crate::together::Split;

/// The splits of every index of a search. They are opened once an index
/// needs to know.
pub(super) struct Everywhere<'a> {
    parts: &'a [Part],
    request: &'a SearchRequest,
    now: i128,
    deadline: Option<Instant>,
    /// Whether it goes on after a page, whose scores went by all indexes
    /// there were.
    goes_on: bool,
    open: OnceCell<Vec<Result<Vec<Arc<Split>>>>>,
}

impl<'a> Everywhere<'a> {
    pub fn new(parts: &'a [Part], request: &'a SearchRequest, moment: Moment<'_>) -> Self {
        Self {
            parts,
            request,
            now: moment.now,
            deadline: request.timeout.map(|timeout| moment.started + timeout),
            goes_on: moment.after.is_some() || request.search_after.is_some(),
            open: OnceCell::new(),
        }
    }

    /// The open splits of the index with this number, and those of all
    /// others. An index that cannot be read says why, and does not count for
    /// the others. Splits for which there was no time do not count either.
    pub async fn splits(
        &self,
        service: &SearchService,
        number: usize,
        opened: &AtomicUsize,
    ) -> Result<(Vec<Arc<Split>>, Vec<Arc<Split>>)> {
        if self.goes_on
            && let Some(gone) = self.parts.iter().find_map(|part| part.gone.clone())
        {
            // Without it all others would score differently than before.
            return Err(gone.into());
        }
        let open_all = || async {
            let until = half_way(self.deadline);
            let each = self.parts.iter().map(|part| self.open(service, part, until, opened));
            futures::future::join_all(each).await
        };
        let all = self.open.get_or_init(open_all).await;
        let own = all[number].clone()?;
        let others = all.iter().enumerate().filter(|(at, _)| *at != number);
        Ok((own, others.filter_map(|(_, splits)| splits.as_ref().ok()).flatten().cloned().collect()))
    }

    async fn open(
        &self,
        service: &SearchService,
        part: &Part,
        until: Option<Instant>,
        opened: &AtomicUsize,
    ) -> Result<Vec<Arc<Split>>> {
        if part.gone.is_some() {
            return Ok(Vec::new());
        }
        let ctx = service.context(&part.manifest).await?;
        let (index, schema) = (part.manifest.config.name.as_str(), ctx.builder.mapper().schema());
        let request = part.filter.as_ref().map(|filter| filtered(self.request, filter));
        let query = request.as_ref().unwrap_or(self.request).query.as_ref();
        let bounds = match (query, &ctx.config.timestamp_field) {
            (Some(dsl), Some(field)) => ctx.builder.time_bounds(dsl, field, self.now),
            _ => (None, None),
        };
        let wanted: Vec<_> =
            part.manifest.splits.iter().filter(|split| overlaps(split.time_range, bounds)).collect();
        let mut splits = Vec::with_capacity(wanted.len());
        for some in wanted.chunks(service.inner.config.split_concurrency.max(1)) {
            if until.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            let opening = some.iter().map(|split| service.reader(index, split, schema, opened));
            let open = futures::future::try_join_all(opening).await?;
            splits.extend(open.iter().map(|open| open.stats.split().clone()));
        }
        Ok::<_, Error>(splits)
    }
}
