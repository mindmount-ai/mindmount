use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use serde::Deserialize;

const ENV_PREFIX: &str = "AGENT_FS_";
const AUTH_MODE_ENV: &str = "AGENT_FS_AUTH_MODE";
const REDACTED: &str = "<redacted>";

/// `Debug` redacts `database_url`, which carries the database password.
#[derive(Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: SocketAddr,
    pub database_url: String,
    #[serde(default)]
    pub auth: AuthConfig,
    pub blobs: BlobConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub jobs: JobsConfig,
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field("listen_addr", &self.listen_addr)
            .field("database_url", &REDACTED)
            .field("auth", &self.auth)
            .field("blobs", &self.blobs)
            .field("limits", &self.limits)
            .field("jobs", &self.jobs)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    #[default]
    Jwt,
    None,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
    #[serde(default)]
    pub issuers: Vec<IssuerConfig>,
    #[serde(default)]
    pub allow_hs256: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IssuerConfig {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: Option<String>,
    pub public_key_file: Option<PathBuf>,
    /// Name of the env var holding an HS256 secret. Used only when `allow_hs256` is true.
    pub hs256_secret_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlobBackend {
    S3,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BlobConfig {
    pub backend: BlobBackend,
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub endpoint: Option<String>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default = "default_prefix")]
    pub prefix: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub inline_text_max_bytes: usize,
    pub edit_blob_max_bytes: u64,
    pub write_batch_max_items: usize,
    pub write_batch_max_bytes: usize,
    pub read_batch_max_bytes: usize,
    pub list_max: usize,
    pub large_upload_concurrency: usize,
    pub upload_part_bytes: usize,
    pub upload_parts_in_flight: usize,
    pub max_link_hops: u8,
    pub metadata_header_max_bytes: usize,
    pub context_header_max_bytes: usize,
    pub presign_ttl_secs: u64,
    pub snapshot_retention_days: u32,
    pub snapshot_keep_last: u32,
    pub max_inline_text_setting: usize,
    pub metadata_max_bytes: usize,
    pub batch_max_paths: usize,
    pub search_link_depth: i32,
    pub search_max_scopes: usize,
    pub glob_max: usize,
    pub glob_default: usize,
    pub search_time_budget_ms: u64,
    pub grep_max: usize,
    pub grep_default: usize,
    pub grep_max_scan_bytes: u64,
    pub grep_max_context: u32,
    pub regex_size_limit: usize,
    pub tree_default_depth: u32,
    pub tree_max_depth: u32,
    pub tree_per_dir: usize,
    pub tree_max_entries: usize,
    /// Database connections per instance.
    pub db_max_connections: u32,
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 5 * 1024 * MIB as u64,
            inline_text_max_bytes: 256 * KIB,
            edit_blob_max_bytes: 5_000_000,
            write_batch_max_items: 1_000,
            write_batch_max_bytes: 50_000_000,
            read_batch_max_bytes: 32 * MIB,
            list_max: 1_000,
            large_upload_concurrency: 32,
            upload_part_bytes: 8 * MIB,
            upload_parts_in_flight: 2,
            max_link_hops: 8,
            metadata_header_max_bytes: 4 * KIB,
            context_header_max_bytes: KIB,
            presign_ttl_secs: 300,
            snapshot_retention_days: 90,
            snapshot_keep_last: 20,
            max_inline_text_setting: MIB,
            metadata_max_bytes: 64 * KIB,
            batch_max_paths: 1_000,
            search_link_depth: 4,
            search_max_scopes: 50,
            glob_max: 1_000,
            glob_default: 200,
            search_time_budget_ms: 10_000,
            grep_max: 1_000,
            grep_default: 200,
            grep_max_scan_bytes: 200_000_000,
            grep_max_context: 10,
            regex_size_limit: 10 * MIB,
            tree_default_depth: 3,
            tree_max_depth: 10,
            tree_per_dir: 20,
            tree_max_entries: 500,
            db_max_connections: 32,
        }
    }
}

impl Limits {
    /// Zero would hang uploads (no part size, no upload slots) or make every request fail.
    pub fn validate(&self) -> Result<(), String> {
        let must_be_positive = [
            ("max_file_bytes", self.max_file_bytes),
            ("upload_part_bytes", self.upload_part_bytes as u64),
            ("upload_parts_in_flight", self.upload_parts_in_flight as u64),
            (
                "large_upload_concurrency",
                self.large_upload_concurrency as u64,
            ),
            ("list_max", self.list_max as u64),
            ("write_batch_max_items", self.write_batch_max_items as u64),
            ("write_batch_max_bytes", self.write_batch_max_bytes as u64),
            ("read_batch_max_bytes", self.read_batch_max_bytes as u64),
            ("presign_ttl_secs", self.presign_ttl_secs),
            ("snapshot_keep_last", u64::from(self.snapshot_keep_last)),
            (
                "max_inline_text_setting",
                self.max_inline_text_setting as u64,
            ),
            ("metadata_max_bytes", self.metadata_max_bytes as u64),
            ("batch_max_paths", self.batch_max_paths as u64),
            ("search_max_scopes", self.search_max_scopes as u64),
            ("glob_max", self.glob_max as u64),
            ("grep_max", self.grep_max as u64),
            ("regex_size_limit", self.regex_size_limit as u64),
            ("grep_max_scan_bytes", self.grep_max_scan_bytes),
            ("tree_max_depth", u64::from(self.tree_max_depth)),
            ("tree_max_entries", self.tree_max_entries as u64),
            ("db_max_connections", u64::from(self.db_max_connections)),
        ];
        match must_be_positive.iter().find(|(_, value)| *value == 0) {
            Some((name, _)) => Err(format!("limits.{name} must be at least 1")),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct JobsConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub unreferenced_grace_secs: u64,
    pub orphan_grace_secs: u64,
    /// How long a keyed write's result is replayed to a retry.
    pub idempotency_retention_secs: u64,
}

const IDEMPOTENCY_RETENTION_SECS: u64 = 86_400;

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 300,
            unreferenced_grace_secs: 3_600,
            orphan_grace_secs: 86_400,
            idempotency_retention_secs: IDEMPOTENCY_RETENTION_SECS,
        }
    }
}

impl JobsConfig {
    /// `tokio::time::interval` panics on a zero period.
    pub fn validate(&self) -> Result<(), String> {
        if self.interval_secs == 0 {
            return Err("jobs.interval_secs must be at least 1".to_owned());
        }
        Ok(())
    }
}

fn default_listen_addr() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 7070))
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

fn default_prefix() -> String {
    "agent-fs".to_owned()
}

impl Config {
    /// File first, then `AGENT_FS_*` env vars (`__` separates nested keys).
    /// `AGENT_FS_AUTH_MODE` is the documented single-underscore alias for `auth.mode`.
    #[allow(clippy::result_large_err)] // figment::Error is the mandated return type
    pub fn load(file: Option<&Path>) -> Result<Self, figment::Error> {
        let mut figment = Figment::new();
        if let Some(file) = file {
            figment = figment.merge(Toml::file(file));
        }
        let config: Self = figment
            .merge(Env::prefixed(ENV_PREFIX).split("__").ignore(&["auth_mode"]))
            .merge(
                Env::raw()
                    .only(&[AUTH_MODE_ENV])
                    .map(|_| "auth.mode".into()),
            )
            .extract()?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.blobs.validate()?;
        self.limits.validate()?;
        self.jobs.validate()
    }
}

impl BlobConfig {
    /// Object keys are `{prefix}/tenants/…`. The orphan sweep matches listed keys against
    /// stored ones, so the prefix must already be in object storage's canonical form: no
    /// empty segments (leading, trailing or doubled `/`), no `.` or `..`, and nothing the
    /// store would percent-encode.
    pub fn validate(&self) -> Result<(), String> {
        let canonical = self.prefix.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        });
        if canonical {
            return Ok(());
        }
        Err(format!(
            "blobs.prefix {:?} must be one or more '/'-separated segments of [A-Za-z0-9._-]",
            self.prefix
        ))
    }
}

#[cfg(test)]
#[allow(clippy::result_large_err)] // figment::Jail closures must return figment::Error
mod tests {
    use std::path::Path;

    use figment::Jail;

    use super::*;

    const MINIMAL: &str = r#"
        database_url = "postgres://localhost/agent_fs"
        [blobs]
        backend = "s3"
        bucket = "agent-fs"
    "#;

    #[test]
    fn loads_file_with_defaults() {
        Jail::expect_with(|jail| {
            jail.create_file("agent-fs.toml", MINIMAL)?;
            let config = Config::load(Some(Path::new("agent-fs.toml")))?;
            assert_eq!(config.auth.mode, AuthMode::Jwt);
            assert_eq!(config.limits.inline_text_max_bytes, 262_144);
            assert_eq!(config.limits.max_file_bytes, 5 * 1024 * 1024 * 1024);
            assert_eq!(config.blobs.prefix, "agent-fs");
            assert_eq!(config.listen_addr.port(), 7070);
            Ok(())
        });
    }

    #[test]
    fn env_overrides_file() {
        Jail::expect_with(|jail| {
            jail.create_file("agent-fs.toml", MINIMAL)?;
            jail.set_env("AGENT_FS_AUTH_MODE", "none");
            jail.set_env("AGENT_FS_BLOBS__BUCKET", "other");
            jail.set_env("AGENT_FS_LIMITS__LIST_MAX", "50");
            let config = Config::load(Some(Path::new("agent-fs.toml")))?;
            assert_eq!(config.auth.mode, AuthMode::None);
            assert_eq!(config.blobs.bucket, "other");
            assert_eq!(config.limits.list_max, 50);
            Ok(())
        });
    }

    /// Every `limits.*` key, each set to a distinct value, lands in its own field.
    #[test]
    fn every_limits_env_key_sets_its_field() {
        const KEYS: [&str; 34] = [
            "max_file_bytes",
            "inline_text_max_bytes",
            "edit_blob_max_bytes",
            "write_batch_max_items",
            "write_batch_max_bytes",
            "read_batch_max_bytes",
            "list_max",
            "large_upload_concurrency",
            "upload_part_bytes",
            "upload_parts_in_flight",
            "max_link_hops",
            "metadata_header_max_bytes",
            "context_header_max_bytes",
            "presign_ttl_secs",
            "snapshot_retention_days",
            "snapshot_keep_last",
            "max_inline_text_setting",
            "metadata_max_bytes",
            "batch_max_paths",
            "search_link_depth",
            "search_max_scopes",
            "glob_max",
            "glob_default",
            "search_time_budget_ms",
            "grep_max",
            "grep_default",
            "grep_max_scan_bytes",
            "grep_max_context",
            "regex_size_limit",
            "tree_default_depth",
            "tree_max_depth",
            "tree_per_dir",
            "tree_max_entries",
            "db_max_connections",
        ];
        const FIRST_VALUE: usize = 101;
        Jail::expect_with(|jail| {
            jail.create_file("agent-fs.toml", MINIMAL)?;
            for (offset, key) in KEYS.iter().enumerate() {
                let value = FIRST_VALUE + offset;
                jail.set_env(format!("AGENT_FS_LIMITS__{}", key.to_uppercase()), value);
            }
            let limits = Config::load(Some(Path::new("agent-fs.toml")))?.limits;
            assert_eq!(limits.max_file_bytes, 101);
            assert_eq!(limits.inline_text_max_bytes, 102);
            assert_eq!(limits.edit_blob_max_bytes, 103);
            assert_eq!(limits.write_batch_max_items, 104);
            assert_eq!(limits.write_batch_max_bytes, 105);
            assert_eq!(limits.read_batch_max_bytes, 106);
            assert_eq!(limits.list_max, 107);
            assert_eq!(limits.large_upload_concurrency, 108);
            assert_eq!(limits.upload_part_bytes, 109);
            assert_eq!(limits.upload_parts_in_flight, 110);
            assert_eq!(limits.max_link_hops, 111);
            assert_eq!(limits.metadata_header_max_bytes, 112);
            assert_eq!(limits.context_header_max_bytes, 113);
            assert_eq!(limits.presign_ttl_secs, 114);
            assert_eq!(limits.snapshot_retention_days, 115);
            assert_eq!(limits.snapshot_keep_last, 116);
            assert_eq!(limits.max_inline_text_setting, 117);
            assert_eq!(limits.metadata_max_bytes, 118);
            assert_eq!(limits.batch_max_paths, 119);
            assert_eq!(limits.search_link_depth, 120);
            assert_eq!(limits.search_max_scopes, 121);
            assert_eq!(limits.glob_max, 122);
            assert_eq!(limits.glob_default, 123);
            assert_eq!(limits.search_time_budget_ms, 124);
            assert_eq!(limits.grep_max, 125);
            assert_eq!(limits.grep_default, 126);
            assert_eq!(limits.grep_max_scan_bytes, 127);
            assert_eq!(limits.grep_max_context, 128);
            assert_eq!(limits.regex_size_limit, 129);
            assert_eq!(limits.tree_default_depth, 130);
            assert_eq!(limits.tree_max_depth, 131);
            assert_eq!(limits.tree_per_dir, 132);
            assert_eq!(limits.tree_max_entries, 133);
            assert_eq!(limits.db_max_connections, 134);
            Ok(())
        });
    }

    /// The same keys in the config file parse like the env vars.
    #[test]
    fn limits_file_keys_set_their_fields() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "agent-fs.toml",
                &format!(
                    "{MINIMAL}\n[limits]\nmax_link_hops = 3\nsearch_time_budget_ms = 250\npresign_ttl_secs = 60\ndb_max_connections = 7\n"
                ),
            )?;
            let limits = Config::load(Some(Path::new("agent-fs.toml")))?.limits;
            assert_eq!(limits.max_link_hops, 3);
            assert_eq!(limits.search_time_budget_ms, 250);
            assert_eq!(limits.presign_ttl_secs, 60);
            assert_eq!(limits.db_max_connections, 7);
            Ok(())
        });
    }

    #[test]
    fn limits_that_must_be_positive_are_validated() {
        let positive = [
            "max_file_bytes",
            "upload_part_bytes",
            "upload_parts_in_flight",
            "large_upload_concurrency",
            "list_max",
            "write_batch_max_items",
            "write_batch_max_bytes",
            "read_batch_max_bytes",
            "presign_ttl_secs",
            "snapshot_keep_last",
            "max_inline_text_setting",
            "metadata_max_bytes",
            "batch_max_paths",
            "search_max_scopes",
            "glob_max",
            "grep_max",
            "regex_size_limit",
            "grep_max_scan_bytes",
            "tree_max_depth",
            "tree_max_entries",
        ];
        for limit in positive {
            Jail::expect_with(|jail| {
                jail.create_file("agent-fs.toml", MINIMAL)?;
                jail.set_env(format!("AGENT_FS_LIMITS__{}", limit.to_uppercase()), "0");
                let error = Config::load(Some(Path::new("agent-fs.toml")))
                    .expect_err("a zero limit is rejected");
                assert!(error.to_string().contains(limit), "{limit}: {error}");
                Ok(())
            });
        }
        assert!(Limits::default().validate().is_ok());
    }

    #[test]
    fn non_canonical_blob_prefixes_are_rejected() {
        for prefix in [
            "",
            "/x",
            "agent-fs/",
            "a//b",
            ".",
            "a/../b",
            "a b",
            "a%2F",
            "ä",
        ] {
            Jail::expect_with(|jail| {
                jail.create_file("agent-fs.toml", MINIMAL)?;
                jail.set_env("AGENT_FS_BLOBS__PREFIX", prefix);
                let error = Config::load(Some(Path::new("agent-fs.toml")))
                    .expect_err("a non-canonical prefix is rejected");
                assert!(
                    error.to_string().contains("blobs.prefix"),
                    "{prefix:?}: {error}"
                );
                Ok(())
            });
        }
        for prefix in ["agent-fs", "a/b.c/d_e-1"] {
            Jail::expect_with(|jail| {
                jail.create_file("agent-fs.toml", MINIMAL)?;
                jail.set_env("AGENT_FS_BLOBS__PREFIX", prefix);
                let config = Config::load(Some(Path::new("agent-fs.toml")))?;
                assert_eq!(config.blobs.prefix, prefix);
                Ok(())
            });
        }
    }

    #[test]
    fn a_zero_job_interval_is_rejected() {
        Jail::expect_with(|jail| {
            jail.create_file("agent-fs.toml", MINIMAL)?;
            jail.set_env("AGENT_FS_JOBS__INTERVAL_SECS", "0");
            let error = Config::load(Some(Path::new("agent-fs.toml")))
                .expect_err("a zero interval is rejected");
            assert!(error.to_string().contains("jobs.interval_secs"), "{error}");
            Ok(())
        });
        assert!(JobsConfig::default().validate().is_ok());
    }

    #[test]
    fn loads_from_env_only() {
        Jail::expect_with(|jail| {
            jail.set_env("AGENT_FS_DATABASE_URL", "postgres://x/y");
            jail.set_env("AGENT_FS_BLOBS__BACKEND", "s3");
            jail.set_env("AGENT_FS_BLOBS__BUCKET", "b");
            let config = Config::load(None)?;
            assert_eq!(config.database_url, "postgres://x/y");
            Ok(())
        });
    }

    #[test]
    fn debug_output_never_shows_the_database_url() {
        Jail::expect_with(|jail| {
            jail.create_file("agent-fs.toml", MINIMAL)?;
            jail.set_env(
                "AGENT_FS_DATABASE_URL",
                "postgres://app:s3cret-password@db.internal/agent_fs?password=s3cret-query",
            );
            let config = Config::load(Some(Path::new("agent-fs.toml")))?;
            for rendered in [format!("{config:?}"), format!("{config:#?}")] {
                assert!(!rendered.contains("s3cret"), "{rendered}");
                assert!(!rendered.contains("db.internal"), "{rendered}");
                assert!(rendered.contains("database_url"), "{rendered}");
                assert!(rendered.contains("listen_addr"), "{rendered}");
            }
            Ok(())
        });
    }
}
