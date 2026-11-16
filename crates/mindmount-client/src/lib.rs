//! HTTP client for mindmount. Paths are percent-encoded once, per segment, from the
//! unencoded `FsPath`; errors are the server's JSON `ApiError` body.

mod auth;
mod body_end;
mod config;
mod endpoints;
mod error;
mod feed;
mod transport;

pub use auth::{Auth, OpenIdentity, OpenPrincipal};
pub use config::{ClientConfig, RetryPolicy};
pub use endpoints::{
    BatchRequest, Download, Fetched, ReadBatchPage, SETTINGS_UPDATE_ATTEMPTS, VersionsTarget,
    WriteCondition, WriteOptions,
};
pub use error::{ClientError, Result, UnrecognizedError};
pub use feed::FeedConnection;
/// Re-exported so callers can build streaming request bodies without their own reqwest dependency.
pub use reqwest;
pub use transport::Client;
pub use uuid::Uuid;
