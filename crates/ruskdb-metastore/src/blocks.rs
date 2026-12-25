//! What the settings `index.blocks.*` forbid, and closing an index.

use std::collections::BTreeMap;

use ruskdb_common::{Error, IndexConfig, Problem, Result};
use serde::Serialize;

use crate::Manifest;

/// What somebody wants to do with an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Look at documents.
    Read,
    /// Add, change or delete documents.
    Write,
    /// Look at mappings and settings.
    ReadMetadata,
    /// Change mappings and settings.
    ChangeMetadata,
    /// Delete the index.
    Delete,
}

struct Block {
    setting: &'static str,
    described: &'static str,
    status: u16,
    forbids: &'static [Access],
}

const BLOCKS: &[Block] = &[
    Block {
        setting: "blocks.read_only",
        described: "FORBIDDEN/5/index read-only (api)",
        status: 403,
        forbids: &[Access::Write, Access::ChangeMetadata, Access::Delete],
    },
    Block {
        setting: "blocks.read",
        described: "FORBIDDEN/7/index read (api)",
        status: 403,
        forbids: &[Access::Read],
    },
    Block {
        setting: "blocks.write",
        described: "FORBIDDEN/8/index write (api)",
        status: 403,
        forbids: &[Access::Write],
    },
    Block {
        setting: "blocks.metadata",
        described: "FORBIDDEN/9/index metadata (api)",
        status: 403,
        forbids: &[Access::ReadMetadata, Access::ChangeMetadata, Access::Delete],
    },
    Block {
        setting: "blocks.read_only_allow_delete",
        described: "TOO_MANY_REQUESTS/12/index read-only / allow delete (api)",
        status: 429,
        forbids: &[Access::Write, Access::ChangeMetadata],
    },
];

fn check(config: &IndexConfig, access: Access) -> Result<()> {
    // Every search and every write comes by here.
    if !config.settings.keys().any(|setting| setting.starts_with("blocks.")) {
        return Ok(());
    }
    let hit = BLOCKS.iter().filter(|block| block.forbids.contains(&access) && config.is_set(block.setting));
    let hit: Vec<&Block> = hit.collect();
    // Trying again helps only if nothing but the last one is in the way.
    let Some(status) = hit.iter().map(|block| block.status).min() else { return Ok(()) };
    let described: Vec<&str> = hit.iter().map(|block| block.described).collect();
    let reason = format!("index [{}] blocked by: [{}];", config.name, described.join(", "));
    Err(Error::from(Problem::new(status, "cluster_block_exception", reason)))
}

/// What is in the way of using an index, for those who want to know.
#[derive(Debug, Serialize)]
pub struct Blocked {
    pub description: &'static str,
    pub retryable: bool,
    /// What cannot be done.
    pub levels: Vec<&'static str>,
}

impl Access {
    fn name(self) -> Option<&'static str> {
        match self {
            Self::Read => Some("read"),
            Self::Write => Some("write"),
            Self::ReadMetadata => Some("metadata_read"),
            Self::ChangeMetadata => Some("metadata_write"),
            Self::Delete => None,
        }
    }
}

impl Manifest {
    /// All that is in the way of using the index, by the numbers clients
    /// know it by.
    pub fn blocks(&self) -> BTreeMap<&'static str, Blocked> {
        let mut out = BTreeMap::new();
        if self.config.closed {
            let levels = vec!["read", "write"];
            out.insert("4", Blocked { description: "index closed", retryable: false, levels });
        }
        for block in BLOCKS.iter().filter(|block| self.config.is_set(block.setting)) {
            // Described as `FORBIDDEN/5/index read-only (api)`.
            let mut parts = block.described.splitn(3, '/').skip(1);
            let (Some(number), Some(description)) = (parts.next(), parts.next()) else { continue };
            let levels = block.forbids.iter().filter_map(|access| access.name()).collect();
            out.insert(number, Blocked { description, retryable: false, levels });
        }
        out
    }

    /// Why nothing can be done with the documents of the index, if that is so.
    pub fn unusable(&self) -> Problem {
        let why = self.config.unusable.as_deref().unwrap_or_default();
        let reason = format!("index [{}] cannot be used: {why}", self.config.name);
        Problem::new(503, "no_shard_available_action_exception", reason)
            .with("index", self.config.name.clone())
            .with("index_uuid", self.uuid.clone())
    }

    /// Refuses what cannot be done with the index: anything that has to do
    /// with documents if it is closed, and what its settings forbid.
    pub fn check(&self, access: Access) -> Result<()> {
        if self.config.closed && matches!(access, Access::Read | Access::Write) {
            return Err(Problem::bad("index_closed_exception", "closed")
                .with("index_uuid", self.uuid.clone())
                .with("index", self.config.name.clone())
                .into());
        }
        if self.config.unusable.is_some() && matches!(access, Access::Read | Access::Write) {
            return Err(self.unusable().into());
        }
        check(&self.config, access)
    }

    /// Refuses if anything at all is in the way of using the index, also if
    /// that would let it be deleted. For what nobody has asked for.
    pub fn check_unblocked(&self) -> Result<()> {
        let blocks = self.blocks();
        if blocks.is_empty() {
            return Ok(());
        }
        let described: Vec<&str> = blocks.values().map(|block| block.description).collect();
        let reason = format!("index [{}] blocked by: [{}];", self.config.name, described.join(", "));
        Err(Problem::new(403, "cluster_block_exception", reason).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_block_stops_what_it_is_for() {
        use Access::*;
        let all = [Read, Write, ReadMetadata, ChangeMetadata, Delete];
        for (blocks, allowed) in [
            (&[][..], &all[..]),
            (&["read"], &[Write, ReadMetadata, ChangeMetadata, Delete]),
            (&["write"], &[Read, ReadMetadata, ChangeMetadata, Delete]),
            (&["read_only"], &[Read, ReadMetadata]),
            (&["read_only_allow_delete"], &[Read, ReadMetadata, Delete]),
            (&["metadata"], &[Read, Write]),
            (&["read", "write", "metadata"], &[]),
        ] {
            let mut config = IndexConfig { name: "x".into(), ..Default::default() };
            config.settings.insert("blocks.write".into(), "false".into());
            for block in blocks {
                config.settings.insert(format!("blocks.{block}"), "true".into());
            }
            for access in all {
                assert_eq!(
                    check(&config, access).is_ok(),
                    allowed.contains(&access),
                    "{blocks:?} {access:?}"
                );
            }
        }
    }
}
