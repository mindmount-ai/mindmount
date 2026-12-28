//! The integration tests as one test binary. Each test binary starts its own Postgres
//! and S3 containers, so one binary per file spent most of the run starting containers.

#[path = "../common/mod.rs"]
mod common;

mod access;
mod acl;
mod anchors;
mod batch;
mod blobs;
mod browse;
mod chunks;
mod client;
mod commands;
mod concealment;
mod concurrency;
mod content_hash;
mod db;
mod edit;
mod errors;
mod executable;
mod faults;
mod feed;
mod file_removal;
mod files_delete;
mod files_patch;
mod files_read;
mod files_write;
mod folders;
mod health;
mod history;
mod idempotency;
mod ingest;
mod instances;
mod isolation;
mod jobs;
mod links;
mod locks;
mod moves;
mod object_queue;
mod rename_over;
mod resolver;
mod schema;
mod scopes;
mod search;
mod settings;
mod statement_counts;
mod tenancy;
mod tree;
