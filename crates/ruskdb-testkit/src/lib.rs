//! Shared fixtures for tests and benchmarks: an in-memory cluster and a
//! deterministic generator of log-like documents.

mod cluster;
mod generator;

pub use cluster::TestCluster;
pub use generator::{LEVELS, LogGenerator, SERVICES};

use ruskdb_common::{FieldMapping, FieldType, IndexConfig, Mapping};
use ruskdb_storage::{Storage, StorageOptions};

/// A fresh in-memory object store with default options.
pub fn memory_storage() -> Storage {
    memory_storage_with(StorageOptions::default())
}

pub fn memory_storage_with(options: StorageOptions) -> Storage {
    Storage::from_uri("memory://", options).expect("in-memory storage always opens")
}

/// Builds an index config from `(field, type)` pairs.
pub fn index_config(name: &str, fields: &[(&str, FieldType)], timestamp_field: Option<&str>) -> IndexConfig {
    IndexConfig {
        name: name.to_string(),
        mapping: Mapping {
            properties: fields
                .iter()
                .map(|(field, field_type)| (field.to_string(), FieldMapping::new(*field_type)))
                .collect(),
        },
        timestamp_field: timestamp_field.map(str::to_string),
        format: ruskdb_common::CURRENT_FORMAT,
        ..IndexConfig::default()
    }
}

/// The mapping for documents produced by [`LogGenerator`].
pub fn logs_config(name: &str) -> IndexConfig {
    index_config(
        name,
        &[
            ("message", FieldType::Text),
            ("level", FieldType::Keyword),
            ("service", FieldType::Keyword),
            ("status", FieldType::Long),
            ("latency_ms", FieldType::Double),
            ("ok", FieldType::Boolean),
            ("ts", FieldType::Date),
        ],
        Some("ts"),
    )
}
