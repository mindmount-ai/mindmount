//! The change feed (spec `docs/specs/2026-11-16-change-feed.md`): one websocket per mount,
//! folder subscriptions held in the instance's memory, and a Postgres snapshot as the cursor.

pub mod check;
pub mod connection;
pub mod groups;
pub mod hub;
pub mod lines;
pub mod matching;
pub mod rows;
pub mod task;
