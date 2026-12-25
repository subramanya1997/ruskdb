//! Streams for logs that can be turned on: `logs.otel`, `logs.ecs`, and the
//! older `logs`. Once one is, what is written goes to the stream itself, and
//! only its pipelines spread documents over its children, `logs.otel.nginx`
//! for instance.

use std::collections::BTreeSet;
use std::time::Duration;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_ingest::{Action, DocInput};
use ruskdb_metastore::registry::Section;
use serde::{Deserialize, Serialize};

use crate::Node;
use crate::warnings::warn;

/// The streams there can be.
pub(crate) const LOGS: [&str; 3] = ["logs", "logs.ecs", "logs.otel"];

/// What a request that writes to such a stream may say. None of it changes
/// what is written.
const ALLOWED: [&str; 6] = ["error_trace", "filter_path", "format", "human", "pretty", "timeout"];

/// Those that are turned on.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct LogStreams(BTreeSet<String>);

impl Section for LogStreams {
    const NAME: &'static str = "log_streams";
}

fn is_child(name: &str, stream: &str) -> bool {
    name.strip_prefix(stream).is_some_and(|rest| rest.starts_with('.'))
}

/// Whether an index of this name may have to do with these streams.
pub(crate) fn may_be_logs(name: &str) -> bool {
    name == LOGS[0] || is_child(name, LOGS[0])
}

impl LogStreams {
    pub fn is_enabled(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    /// The stream that an index is a child of, the closest if there are two.
    pub fn parent_of(&self, name: &str) -> Option<&str> {
        let parents = self.0.iter().filter(|stream| is_child(name, stream)).map(String::as_str);
        parents.max_by_key(|stream| stream.len()).filter(|_| !self.is_enabled(name))
    }

    /// Refuses a document that a request sends to a child of a stream, or to
    /// a stream with more than the document. `params` are the names of what
    /// the request says, `pipeline` the one it names for this document.
    pub fn check<'a>(
        &self,
        name: &str,
        doc: &DocInput,
        params: impl Iterator<Item = &'a str>,
        pipeline: Option<&str>,
    ) -> Result<()> {
        if !matches!(doc.action, Action::Create | Action::Index) {
            return Ok(());
        }
        if let Some(stream) = self.parent_of(name) {
            return Err(Error::invalid(format!(
                "Direct writes to child streams are prohibited. Index directly into the [{stream}] stream instead"
            )));
        }
        if !self.is_enabled(name) {
            return Ok(());
        }
        let used: BTreeSet<&str> = params.filter(|param| !ALLOWED.contains(param)).collect();
        if !used.is_empty() {
            let used: Vec<&str> = used.into_iter().collect();
            return Err(Error::invalid(format!(
                "When writing to a stream, only the following parameters are allowed: [{}] however the following \
                 were used: [{}]",
                ALLOWED.join(", "),
                used.join(", ")
            )));
        }
        match pipeline {
            Some(pipeline) => Err(Error::invalid(format!(
                "Cannot provide a pipeline when writing to a stream however the [{pipeline}] pipeline was provided \
                 when writing to the [{name}] stream"
            ))),
            None => Ok(()),
        }
    }
}

impl Node {
    /// Which of these streams are turned on.
    pub(crate) async fn log_streams(&self) -> Result<std::sync::Arc<LogStreams>> {
        self.metastore.registry().read(self.config.search.manifest_staleness).await
    }

    /// Turns one of these streams on or off. What is in its indexes stays.
    pub(crate) async fn turn_log_stream(&self, name: &str, on: bool) -> Result<()> {
        if !LOGS.contains(&name) {
            return Err(Error::invalid(format!("Unknown stream type [{name}]")));
        }
        if name == LOGS[0] {
            warn(
                "The 'logs' stream is deprecated. Use individual stream names such as 'logs.otel' and 'logs.ecs' \
                 instead"
                    .into(),
            );
        }
        let registry = self.metastore.registry();
        let known = registry.read::<LogStreams>(Duration::ZERO).await?;
        if known.is_enabled(name) == on {
            return Ok(());
        }
        if on {
            self.metastore.names_changed();
            let (indexes, streams) =
                tokio::try_join!(self.metastore.index_names(), self.metastore.streams(Duration::ZERO))?;
            let names = indexes.iter().map(String::as_str).chain(streams.iter().map(|(name, _)| name));
            if { names }.any(|index| index == name || is_child(index, name)) {
                let reason = format!(
                    "Cannot enable streams: indices named '{name}' or starting with '{name}.' already exist."
                );
                return Err(Problem::new(409, "status_exception", reason).into());
            }
        }
        let edit = |streams: &mut LogStreams| {
            if on {
                streams.0.insert(name.to_string())
            } else {
                streams.0.remove(name)
            };
            Ok(())
        };
        registry.update(edit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As in Elasticsearch 9.6.
    #[test]
    fn what_requests_may_write_to_streams() {
        let on = |names: &[&str]| LogStreams(names.iter().map(|name| name.to_string()).collect());
        let check = |streams: &LogStreams, name: &str, params: &[&str], pipeline| {
            let doc = DocInput::default();
            streams.check(name, &doc, params.iter().copied(), pipeline).map_err(|e| e.to_string())
        };
        let (none, otel, both) = (on(&[]), on(&["logs.otel"]), on(&["logs", "logs.otel"]));
        for (streams, name, stream) in [
            (&none, "logs.otel.a", None),
            (&otel, "logs.otel.a", Some("logs.otel")),
            (&otel, "logs.otel", None),
            (&otel, "logs.ecs.a", None),
            (&otel, "logs.otela", None),
            (&both, "logs.otel", None),
            (&both, "logs.otel.a", Some("logs.otel")),
            (&both, "logs.a", Some("logs")),
        ] {
            assert_eq!(streams.parent_of(name), stream, "{name}");
            assert_eq!(check(streams, name, &[], None).is_err(), stream.is_some(), "{name}");
        }
        assert!(check(&otel, "logs.otel", &["timeout", "error_trace"], None).is_ok());
        let refused = check(&otel, "logs.otel", &["timeout", "routing"], None).unwrap_err();
        assert!(refused.ends_with("however the following were used: [routing]"), "{refused}");
        assert!(check(&otel, "logs.otel", &[], Some("p")).is_err());
        assert!(check(&otel, "other", &["routing"], Some("p")).is_ok());
        let deletion = DocInput { action: Action::Delete, ..DocInput::default() };
        assert!(otel.check("logs.otel.a", &deletion, std::iter::empty(), None).is_ok());
    }
}
