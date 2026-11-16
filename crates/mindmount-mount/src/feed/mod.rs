//! The mount's side of the change feed (spec "5. The mount"): which folders are subscribed, on
//! which connection and from which cursor ([`state`]); whether an answer is still valid
//! ([`trust`]); and what a line does to the record the mount holds ([`line_rule`]). No network
//! here: the feed task drives these with the messages it receives.

pub mod line_rule;
pub mod state;
pub mod trust;

pub use line_rule::{Held, LineAction};
pub use state::{ConnectionFeed, FeedState, FolderFeed, FolderStatus, Subscribe};
pub use trust::RecordFacts;
