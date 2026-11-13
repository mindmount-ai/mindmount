//! Group commit: saves and deletes are queued and sent as one batch (spec "Mount: group
//! commit"). This module holds the pure part, the queue and its merge rules; it touches no
//! kernel, file or network state.

mod queue;
mod sender;

pub(crate) use queue::{Condition, Entry, EntryKind, Queue};
pub(crate) use sender::{DeleteQueued, GroupCommit};
