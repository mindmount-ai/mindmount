//! The change feed (spec `docs/specs/2026-11-16-change-feed.md`). Every check reads the rows
//! of all tenants, and the tests share one database, so each test looks only at its own
//! tenants' rows.

pub(crate) mod connection;
mod delivery;
mod endings;
mod lines;
mod rows;
