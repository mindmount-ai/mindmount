//! The mount's side of the change feed (spec "5. The mount"): which folders are subscribed, on
//! which connection and from which cursor ([`state`]); whether an answer is still valid
//! ([`trust`]); what a line does to the record the mount holds ([`line_rule`]); the requests a
//! line can race ([`in_flight`]); the state the caches share ([`shared`]); and the task that
//! keeps the websocket ([`task`]).

pub mod in_flight;
pub mod line_rule;
pub mod shared;
pub mod state;
pub mod task;
pub mod trust;

pub use in_flight::{Asks, InFlight, InFlightGuard};
pub use line_rule::{Held, LineAction};
pub use shared::{Feed, FeedReport, Link, Validity};
pub use state::{ConnectionFeed, FeedState, FolderFeed, FolderStatus, Subscribe};
pub use task::{FeedTask, OpenFeed, Reconnect};
pub use trust::RecordFacts;
