//! The nodes that whoever runs the cluster wants it to have. An orchestrator
//! keeps its plan here, and sees which of the nodes are there. The plan
//! changes nothing about what nodes do: each of them can do everything.

use std::collections::BTreeMap;
use std::time::Duration;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Section;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Node;
use crate::identity::Identity;

/// The largest a plan may be. It shares the registry, which every node reads
/// whole after a change.
pub(crate) const MAX_BYTES: usize = 1 << 20;

/// How long a node that could not say that it is there waits before it tries
/// again.
const PATIENCE: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Desired {
    #[serde(default)]
    pub latest: Option<Plan>,
}

impl Section for Desired {
    const NAME: &'static str = "desired_nodes";
}

/// One version of what is wanted. Versions of a history follow each other.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Plan {
    pub history: String,
    pub version: i64,
    /// By their external ids.
    pub nodes: BTreeMap<String, Wanted>,
    /// The ids of those that have been running since this version was put,
    /// by their external ids. One that has stopped since is still in here.
    #[serde(default)]
    pub there: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Wanted {
    /// By their full names: text, lists of text, or null.
    pub settings: Map<String, Value>,
    pub processors: Processors,
    /// In bytes, or -1.
    pub memory: i64,
    pub storage: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Processors {
    Exactly(f64),
    Within { min: f64, max: Option<f64> },
}

impl Plan {
    /// Whether this one may take the place of another, or is the same.
    fn may_follow(&self, known: &Plan) -> Result<()> {
        let (history, version) = (&self.history, self.version);
        if *history != known.history || version > known.version {
            return Ok(());
        }
        if version < known.version {
            let reason = format!(
                "version [{version}] has been superseded by version [{}] for history [{history}]",
                known.version
            );
            return Err(Problem::new(409, "version_conflict_exception", reason).into());
        }
        if self.nodes != known.nodes {
            return Err(Error::invalid(format!(
                "Desired nodes with history [{history}] and version [{version}] already exists with a different \
                 definition"
            )));
        }
        Ok(())
    }

    fn is_version_of(&self, other: &Plan) -> bool {
        self.is(&other.history, other.version)
    }

    fn is(&self, history: &str, version: i64) -> bool {
        self.history == history && self.version == version
    }

    /// Notes that a node is there, if it is wanted. A node has no external id
    /// besides its name.
    fn mark(&mut self, who: &Identity) {
        if self.nodes.contains_key(&who.name) {
            self.there.insert(who.name.clone(), who.id.clone());
        }
    }
}

impl Node {
    /// The newest plan, as of now.
    pub(crate) async fn plan(&self) -> Result<Option<Plan>> {
        Ok(self.metastore.registry().read::<Desired>(Duration::ZERO).await?.latest.clone())
    }

    /// Puts a plan in the place of the newest one, and returns whether that
    /// was of another history.
    pub(crate) async fn put_plan(&self, plan: &Plan) -> Result<bool> {
        let edit = |known: &mut Desired| {
            if let Some(known) = &known.latest {
                plan.may_follow(known)?;
                if plan.is_version_of(known) {
                    return Ok(false);
                }
            }
            let mut new = plan.clone();
            new.mark(&self.identity);
            let replaced = known.latest.replace(new);
            Ok(replaced.is_some_and(|old| old.history != plan.history))
        };
        self.metastore.registry().update(edit).await
    }

    /// Whether a plan could be put now.
    pub(crate) async fn try_plan(&self, plan: &Plan) -> Result<()> {
        self.plan().await?.map_or(Ok(()), |known| plan.may_follow(&known))
    }

    pub(crate) async fn forget_plan(&self) -> Result<()> {
        let forget = |known: &mut Desired| {
            known.latest = None;
            Ok(())
        };
        self.metastore.registry().update(forget).await
    }

    /// Notes in the newest plan that this node is there, unless that is known.
    /// `told` is the history and version that it has noted this in last.
    async fn tell_if_wanted(&self, told: &mut Option<(String, i64)>) -> Result<()> {
        let who = &self.identity;
        // As the node knows it: it keeps looking for changes anyway.
        let known = self.metastore.registry().read::<Desired>(Duration::MAX).await?;
        let Some(plan) = known.latest.as_ref().filter(|plan| plan.nodes.contains_key(&who.name)) else {
            return Ok(());
        };
        match plan.there.get(&who.name) {
            Some(id) if *id == who.id => return Ok(()),
            // Itself before it was started again, or another node of the same
            // name: the two must not take turns for ever.
            Some(_) if told.as_ref().is_some_and(|(history, version)| plan.is(history, *version)) => {
                return Ok(());
            }
            _ => {}
        }
        let edit = |newest: &mut Desired| {
            // What has been put or taken away since is as it should be.
            if let Some(newest) = newest.latest.as_mut().filter(|newest| newest.is_version_of(plan)) {
                newest.mark(who);
            }
            Ok(())
        };
        self.metastore.registry().update(edit).await?;
        *told = Some((plan.history.clone(), plan.version));
        Ok(())
    }
}

/// Has a node say that it is there whenever it is wanted by a new plan.
pub async fn tell_when_wanted(node: Node, every: Duration) {
    let mut told = None;
    loop {
        let pause = match node.tell_if_wanted(&mut told).await {
            Ok(()) => every,
            Err(error) => {
                tracing::warn!(%error, "could not note among the desired nodes that this one is there");
                PATIENCE
            }
        };
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeConfig;

    fn plan(history: &str, version: i64, names: &[&str]) -> Plan {
        let wanted =
            Wanted { settings: Map::new(), processors: Processors::Exactly(1.0), memory: 1, storage: 1 };
        let nodes = names.iter().map(|name| (name.to_string(), wanted.clone())).collect();
        Plan { history: history.into(), version, nodes, there: BTreeMap::new() }
    }

    #[tokio::test]
    async fn nodes_say_once_that_they_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str, scratch: &str| {
            let mut config = NodeConfig::new(dir.path().join("bucket").to_str().unwrap());
            config.ingest.data_dir = dir.path().join(scratch);
            config.name = name.into();
            Node::open(config).unwrap()
        };
        let (a, b, twin) = (open("a", "1"), open("b", "2"), open("b", "3"));
        let writes = async || a.metastore.registry().version(Duration::ZERO).await.unwrap();
        let there = async || a.plan().await.unwrap().unwrap().there;
        let refresh = async |node: &Node| node.metastore.registry().refresh().await.unwrap();

        a.put_plan(&plan("h", 1, &["a", "b", "c"])).await.unwrap();
        assert_eq!(there().await.into_keys().collect::<Vec<_>>(), ["a"]);
        let (mut told, mut twin_told) = (None, None);
        for _ in 0..3 {
            for (node, told) in [(&b, &mut told), (&twin, &mut twin_told)] {
                refresh(node).await;
                node.tell_if_wanted(told).await.unwrap();
            }
        }
        assert_eq!(there().await["b"], twin.identity.id, "whoever comes last");
        assert_eq!(writes().await, 3, "once each");

        // It says so to every version, but not to one that has gone since.
        refresh(&b).await;
        a.put_plan(&plan("h", 2, &["a", "b"])).await.unwrap();
        let before = writes().await;
        b.tell_if_wanted(&mut None).await.unwrap();
        assert_eq!((there().await.len(), writes().await), (1, before));
        refresh(&b).await;
        a.forget_plan().await.unwrap();
        b.tell_if_wanted(&mut told).await.unwrap();
        assert!(a.plan().await.unwrap().is_none());
        a.put_plan(&plan("h", 2, &["b"])).await.unwrap();
        refresh(&b).await;
        b.tell_if_wanted(&mut told).await.unwrap();
        assert_eq!(there().await["b"], b.identity.id, "a new plan, whatever its version");
    }

    #[test]
    fn versions_follow_each_other() {
        let known = plan("h", 5, &["a"]);
        for (next, status) in [
            (plan("h", 5, &["a"]), None),
            (plan("h", 6, &["b"]), None),
            (plan("i", 0, &["b"]), None),
            (plan("h", 5, &["b"]), Some(400)),
            (plan("h", 4, &["a"]), Some(409)),
        ] {
            let status_of = |error: Error| match error {
                Error::Problem(problem) => problem.status,
                _ => 400,
            };
            assert_eq!(next.may_follow(&known).err().map(status_of), status, "{next:?}");
        }
    }
}
