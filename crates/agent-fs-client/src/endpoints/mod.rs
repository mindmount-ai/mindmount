//! One impl block of `Client` per endpoint family.

mod admin;
mod batch;
mod files;
mod history;
mod search;
mod tree;

pub use batch::ReadBatchPage;
pub use files::{Download, Fetched, WriteCondition, WriteOptions};
