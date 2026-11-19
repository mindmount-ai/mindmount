//! One impl block of `Client` per endpoint family.

mod admin;
mod batch;
mod files;
mod history;
mod search;
mod tree;

pub use admin::SETTINGS_UPDATE_ATTEMPTS;
pub use batch::{BatchRequest, ReadBatchPage};
pub use files::{Download, Fetched, WriteCondition, WriteOptions};
pub use history::{ChangesFilter, VersionsTarget};
