pub mod access;
pub mod acl;
pub mod advisory_locks;
pub mod anchors;
pub mod at;
pub mod audit;
pub mod batch;
pub mod budget;
pub mod copy;
pub mod edit;
pub mod external_key;
pub mod files;
pub mod folder_versions;
pub mod folders;
pub mod history;
pub mod history_policy;
pub mod idempotency;
pub mod ids;
pub mod links;
pub mod listing;
pub mod locking;
pub mod media;
pub mod moves;
pub mod ndjson;
pub mod node;
pub mod object_queue;
pub mod operation;
pub mod preconditions;
pub mod purge;
mod rename_over;
pub mod resolver;
pub mod restore;
pub mod search;
pub mod settings;
pub mod stat;
pub mod subtree;
pub mod tree;
pub mod versions;
pub mod write;

/// A count as the database takes it, for a `LIMIT`, a bound or a page-size comparison.
/// Saturates: a `Vec` length cannot reach `i64::MAX`, and a limit that high means no limit.
pub(crate) fn sql_count(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}
