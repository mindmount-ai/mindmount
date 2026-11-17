use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use figment::Figment;
use figment::providers::{Env, Format, Toml};
use mindmount_proto::limits::DEFAULT_INLINE_MAX_BYTES;
use reqwest::Url;
use serde::{Deserialize, Deserializer};

use crate::blobs::{MAX_FILE_BYTES_CEILING, S3_MAX_PARTS, S3_MIN_PART_BYTES};

const ENV_PREFIX: &str = "MINDMOUNT_";
const AUTH_MODE_ENV: &str = "MINDMOUNT_AUTH_MODE";
const REDACTED: &str = "<redacted>";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("limits.{0} must be at least 1")]
    NotPositive(&'static str),
    /// A zero period makes the job due at every check, so it would run back to back.
    #[error("jobs.{0} must be at least 1")]
    ZeroJobInterval(&'static str),
    /// A zero interval would run the feed's checks back to back.
    #[error("feed.check_interval_ms must be at least 1")]
    ZeroFeedCheckInterval,
    #[error("feed.connection_age_min_secs must not exceed feed.connection_age_max_secs")]
    FeedConnectionAgeRange,
    /// A zero limit would start every feed over at every check with a row.
    #[error("feed.check_row_limit must be at least 1")]
    ZeroFeedCheckRowLimit,
    /// A zero timeout would turn the timeout off: Postgres reads 0 as "no limit".
    #[error("feed.check_statement_timeout_ms must be at least 1")]
    ZeroFeedCheckStatementTimeout,
    /// A tenant's own inline limit may not pass the ceiling (tenant settings refuse it), so
    /// neither may the default: the ceiling bounds every item body `/v1/batch` stores inline
    /// and every `PUT` body read into memory.
    #[error(
        "limits.inline_max_bytes ({inline_max_bytes}) must not exceed limits.max_inline_setting ({max_inline_setting})"
    )]
    InlineDefaultAboveCeiling {
        inline_max_bytes: usize,
        max_inline_setting: usize,
    },
    /// A part-copy plan of a file cannot exceed 10,000 parts, and its parts are at least 5 MiB
    /// except the last, so a larger limit could allow a plan that cannot run; no fallback
    /// exists, so the server refuses to start instead.
    #[error(
        "limits.max_file_bytes ({max_file_bytes}) must not exceed {limit} bytes ({parts} parts of at least {part_bytes} bytes)",
        limit = MAX_FILE_BYTES_CEILING,
        parts = S3_MAX_PARTS,
        part_bytes = S3_MIN_PART_BYTES,
    )]
    MaxFileBytesBeyondPartCount { max_file_bytes: u64 },
    #[error("limits.db_max_connections must be at least 3 when jobs.enabled is true")]
    TooFewConnectionsForJobs,
    #[error("blobs.prefix {0:?} must be one or more '/'-separated segments of [A-Za-z0-9._-]")]
    NonCanonicalBlobPrefix(String),
    #[error("issuer {0}: set public_key_file or jwks_url, not both")]
    ConflictingIssuerKeys(String),
    #[error("issuer {issuer}: jwks_url is not a valid URL: {reason}")]
    InvalidJwksUrl { issuer: String, reason: String },
    #[error("issuer {0}: set public_key_file, jwks_url or hs256_secret_env")]
    NoIssuerKeys(String),
    #[error("issuer {0}: hs256_secret_env needs auth.allow_hs256 = true")]
    Hs256NotAllowed(String),
}

/// `Debug` redacts `database_url`, which carries the database password.
#[derive(Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: SocketAddr,
    /// Prometheus `/metrics` has no authentication, so it has its own listener that a
    /// deployment keeps off the public network.
    #[serde(default = "default_metrics_listen_addr")]
    pub metrics_listen_addr: SocketAddr,
    pub database_url: String,
    #[serde(default)]
    pub auth: AuthConfig,
    pub blobs: BlobConfig,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub jobs: JobsConfig,
    #[serde(default)]
    pub feed: FeedConfig,
    /// How long the server keeps serving after a shutdown signal. `/ready` answers 503 from the
    /// signal on, so a load balancer stops sending new requests before the listener closes.
    #[serde(
        rename = "shutdown_drain_secs",
        default = "default_shutdown_drain",
        deserialize_with = "duration_from_secs"
    )]
    pub shutdown_drain: Duration,
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field("listen_addr", &self.listen_addr)
            .field("metrics_listen_addr", &self.metrics_listen_addr)
            .field("database_url", &REDACTED)
            .field("auth", &self.auth)
            .field("blobs", &self.blobs)
            .field("limits", &self.limits)
            .field("jobs", &self.jobs)
            .field("feed", &self.feed)
            .field("shutdown_drain", &self.shutdown_drain)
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

impl AuthMode {
    /// The mode as configured (`auth.mode`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jwt => "jwt",
            Self::None => "none",
        }
    }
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

impl AuthConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.allow_hs256 {
            return Ok(());
        }
        match self
            .issuers
            .iter()
            .find(|issuer| matches!(issuer.keys, IssuerKeys::Hs256Env(_)))
        {
            Some(issuer) => Err(ConfigError::Hs256NotAllowed(issuer.issuer.clone())),
            None => Ok(()),
        }
    }
}

/// An issuer as the config file writes it. `IssuerConfig` is what it parses into.
#[derive(Deserialize)]
struct RawIssuerConfig {
    issuer: String,
    audience: String,
    jwks_url: Option<String>,
    public_key_file: Option<PathBuf>,
    /// Name of the env var holding an HS256 secret. Used only when `allow_hs256` is true.
    hs256_secret_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawIssuerConfig")]
pub struct IssuerConfig {
    pub issuer: String,
    pub audience: String,
    pub keys: IssuerKeys,
}

/// Where an issuer's verification keys come from: exactly one source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuerKeys {
    PublicKeyFile(PathBuf),
    Jwks(Url),
    /// The name of the env var holding an HS256 secret; needs `auth.allow_hs256`.
    Hs256Env(String),
}

impl TryFrom<RawIssuerConfig> for IssuerConfig {
    type Error = ConfigError;

    /// An asymmetric source wins over `hs256_secret_env`, which is then ignored.
    fn try_from(raw: RawIssuerConfig) -> Result<Self, ConfigError> {
        let keys = match (raw.public_key_file, raw.jwks_url, raw.hs256_secret_env) {
            (Some(_), Some(_), _) => return Err(ConfigError::ConflictingIssuerKeys(raw.issuer)),
            (Some(file), None, _) => IssuerKeys::PublicKeyFile(file),
            (None, Some(url), _) => {
                IssuerKeys::Jwks(
                    Url::parse(&url).map_err(|error| ConfigError::InvalidJwksUrl {
                        issuer: raw.issuer.clone(),
                        reason: error.to_string(),
                    })?,
                )
            }
            (None, None, Some(env)) => IssuerKeys::Hs256Env(env),
            (None, None, None) => return Err(ConfigError::NoIssuerKeys(raw.issuer)),
        };
        Ok(Self {
            issuer: raw.issuer,
            audience: raw.audience,
            keys,
        })
    }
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
    #[serde(default, deserialize_with = "deserialize_optional_url")]
    pub endpoint: Option<Url>,
    #[serde(default)]
    pub force_path_style: bool,
    #[serde(default = "default_prefix")]
    pub prefix: String,
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const GIB: u64 = 1024 * MIB as u64;

/// The `limits` table. Its keys are flat (`limits.list_max`, not `limits.listing.list_max`);
/// the groups only organise them in code, except `history`, which is its own table
/// (`limits.history.max_restore_files`). A field is named after its key, except that a
/// `Duration` drops the key's unit suffix.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Limits {
    #[serde(flatten)]
    pub upload: UploadLimits,
    #[serde(flatten)]
    pub batch: BatchLimits,
    #[serde(flatten)]
    pub listing: ListingLimits,
    #[serde(flatten)]
    pub search: SearchLimits,
    #[serde(flatten)]
    pub links: LinkLimits,
    #[serde(flatten)]
    pub metadata: MetadataLimits,
    #[serde(flatten)]
    pub tenant_defaults: TenantDefaults,
    #[serde(flatten)]
    pub database: DatabaseLimits,
    pub history: HistoryLimits,
}

impl Limits {
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.upload.validate()?;
        self.batch.validate()?;
        self.listing.validate()?;
        self.search.validate()?;
        self.links.validate()?;
        self.metadata.validate()?;
        self.tenant_defaults.validate()?;
        self.database.validate()?;
        self.history.validate()
    }
}

/// A limit's key and its value widened to `u64`.
type NamedLimit = (&'static str, u64);

/// Zero would hang uploads (no part size, no upload slots) or make every request fail.
fn require_positive(limits: &[NamedLimit]) -> Result<(), ConfigError> {
    match limits.iter().find(|(_, value)| *value == 0) {
        Some((key, _)) => Err(ConfigError::NotPositive(key)),
        None => Ok(()),
    }
}

/// The requested size, or `default` when none is asked for, capped at `max` and at least 1.
/// It is `.min(max).max(1)`, not `clamp(1, max)`: `clamp` panics on a max of 0, and a
/// `Limits` built in code does not go through `validate`.
pub fn bounded<T: Ord + From<u8>>(requested: Option<T>, default: T, max: T) -> T {
    requested.unwrap_or(default).min(max).max(T::from(1))
}

fn widen(value: usize) -> u64 {
    value as u64
}

fn duration_from_secs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    u64::deserialize(deserializer).map(Duration::from_secs)
}

fn duration_from_millis<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    u64::deserialize(deserializer).map(Duration::from_millis)
}

/// Long enough for a client that pauses between writes; a body silent for longer has stalled.
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Long enough to ride out a burst of large uploads; a client queued for longer is better told
/// to retry than left hanging.
const UPLOAD_SLOT_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UploadLimits {
    pub max_file_bytes: u64,
    pub edit_blob_max_bytes: u64,
    pub large_upload_concurrency: usize,
    pub upload_part_bytes: usize,
    pub upload_parts_in_flight: usize,
    #[serde(rename = "presign_ttl_secs", deserialize_with = "duration_from_secs")]
    pub presign_ttl: Duration,
    #[serde(
        rename = "body_idle_timeout_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub body_idle_timeout: Duration,
    #[serde(
        rename = "upload_slot_wait_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub upload_slot_wait: Duration,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 5 * GIB,
            edit_blob_max_bytes: 5_000_000,
            large_upload_concurrency: 32,
            upload_part_bytes: 8 * MIB,
            upload_parts_in_flight: 2,
            presign_ttl: Duration::from_secs(300),
            body_idle_timeout: BODY_IDLE_TIMEOUT,
            upload_slot_wait: UPLOAD_SLOT_WAIT,
        }
    }
}

impl UploadLimits {
    fn positive_limits(&self) -> [NamedLimit; 7] {
        [
            ("max_file_bytes", self.max_file_bytes),
            ("upload_part_bytes", widen(self.upload_part_bytes)),
            ("upload_parts_in_flight", widen(self.upload_parts_in_flight)),
            (
                "large_upload_concurrency",
                widen(self.large_upload_concurrency),
            ),
            ("presign_ttl_secs", self.presign_ttl.as_secs()),
            ("body_idle_timeout_secs", self.body_idle_timeout.as_secs()),
            ("upload_slot_wait_secs", self.upload_slot_wait.as_secs()),
        ]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())?;
        if self.max_file_bytes > MAX_FILE_BYTES_CEILING {
            return Err(ConfigError::MaxFileBytesBeyondPartCount {
                max_file_bytes: self.max_file_bytes,
            });
        }
        Ok(())
    }
}

/// A buffered body costs about twice its size in memory (up to 72 MiB for a batch: its put
/// bodies and the `items` part), so only a few run at once.
const BUFFERED_BODY_CONCURRENCY: usize = 8;
/// Long enough to ride out a few large batches; a client queued for longer is better told to
/// retry than left hanging.
const BUFFERED_BODY_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BatchLimits {
    pub read_batch_max_bytes: usize,
    pub batch_max_paths: usize,
    pub buffered_body_concurrency: usize,
    #[serde(
        rename = "buffered_body_wait_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub buffered_body_wait: Duration,
}

impl Default for BatchLimits {
    fn default() -> Self {
        Self {
            read_batch_max_bytes: 32 * MIB,
            batch_max_paths: 1_000,
            buffered_body_concurrency: BUFFERED_BODY_CONCURRENCY,
            buffered_body_wait: BUFFERED_BODY_WAIT,
        }
    }
}

impl BatchLimits {
    fn positive_limits(&self) -> [NamedLimit; 4] {
        [
            ("read_batch_max_bytes", widen(self.read_batch_max_bytes)),
            ("batch_max_paths", widen(self.batch_max_paths)),
            (
                "buffered_body_concurrency",
                widen(self.buffered_body_concurrency),
            ),
            ("buffered_body_wait_secs", self.buffered_body_wait.as_secs()),
        ]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

/// Folder listings and `tree`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ListingLimits {
    pub list_max: usize,
    pub tree_default_depth: u32,
    pub tree_max_depth: u32,
    pub tree_per_dir: usize,
    pub tree_max_entries: usize,
    pub max_subtree_nodes: usize,
}

/// Nodes a folder delete or move may touch in one transaction.
const MAX_SUBTREE_NODES: usize = 100_000;

impl Default for ListingLimits {
    fn default() -> Self {
        Self {
            list_max: 1_000,
            tree_default_depth: 3,
            tree_max_depth: 10,
            tree_per_dir: 20,
            tree_max_entries: 500,
            max_subtree_nodes: MAX_SUBTREE_NODES,
        }
    }
}

impl ListingLimits {
    fn positive_limits(&self) -> [NamedLimit; 4] {
        [
            ("list_max", widen(self.list_max)),
            ("tree_max_depth", u64::from(self.tree_max_depth)),
            ("tree_max_entries", widen(self.tree_max_entries)),
            ("max_subtree_nodes", widen(self.max_subtree_nodes)),
        ]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

/// `glob`, `grep`, and the time budget shared by the queries that walk the tree.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SearchLimits {
    pub search_link_depth: i32,
    pub search_max_scopes: usize,
    #[serde(
        rename = "search_time_budget_ms",
        deserialize_with = "duration_from_millis"
    )]
    pub search_time_budget: Duration,
    pub glob_max: usize,
    pub glob_default: usize,
    pub grep_max: usize,
    pub grep_default: usize,
    pub grep_max_scan_bytes: u64,
    pub grep_max_context: u32,
    pub regex_size_limit: usize,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            search_link_depth: 4,
            search_max_scopes: 50,
            search_time_budget: Duration::from_secs(10),
            glob_max: 1_000,
            glob_default: 200,
            grep_max: 1_000,
            grep_default: 200,
            grep_max_scan_bytes: 200_000_000,
            grep_max_context: 10,
            regex_size_limit: 10 * MIB,
        }
    }
}

impl SearchLimits {
    fn positive_limits(&self) -> [NamedLimit; 5] {
        [
            ("search_max_scopes", widen(self.search_max_scopes)),
            ("glob_max", widen(self.glob_max)),
            ("grep_max", widen(self.grep_max)),
            ("regex_size_limit", widen(self.regex_size_limit)),
            ("grep_max_scan_bytes", self.grep_max_scan_bytes),
        ]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

/// Restoring the past: the `limits.history` table.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HistoryLimits {
    /// Files one folder restore may write, return and delete in its one transaction.
    pub max_restore_files: usize,
}

/// Every file a folder restore touches is written in one transaction, with its row and key
/// locks held to the end; a larger folder is restored a subfolder at a time.
const MAX_RESTORE_FILES: usize = 1_000;

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            max_restore_files: MAX_RESTORE_FILES,
        }
    }
}

impl HistoryLimits {
    fn positive_limits(&self) -> [NamedLimit; 1] {
        [("history.max_restore_files", widen(self.max_restore_files))]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LinkLimits {
    pub max_link_hops: u8,
}

impl Default for LinkLimits {
    fn default() -> Self {
        Self { max_link_hops: 8 }
    }
}

impl LinkLimits {
    fn positive_limits(&self) -> [NamedLimit; 0] {
        []
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

/// File metadata (the header on upload and the `metadata` endpoint) and the audit context
/// header.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MetadataLimits {
    pub metadata_header_max_bytes: usize,
    pub metadata_max_bytes: usize,
    pub context_header_max_bytes: usize,
}

impl Default for MetadataLimits {
    fn default() -> Self {
        Self {
            metadata_header_max_bytes: 4 * KIB,
            metadata_max_bytes: 64 * KIB,
            context_header_max_bytes: KIB,
        }
    }
}

impl MetadataLimits {
    fn positive_limits(&self) -> [NamedLimit; 1] {
        [("metadata_max_bytes", widen(self.metadata_max_bytes))]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

/// Defaults for a tenant's settings, and the ceiling a tenant may raise its inline
/// threshold to.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TenantDefaults {
    pub inline_max_bytes: usize,
    pub max_inline_setting: usize,
}

impl Default for TenantDefaults {
    fn default() -> Self {
        Self {
            inline_max_bytes: DEFAULT_INLINE_MAX_BYTES,
            max_inline_setting: MIB,
        }
    }
}

impl TenantDefaults {
    fn positive_limits(&self) -> [NamedLimit; 1] {
        [("max_inline_setting", widen(self.max_inline_setting))]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())?;
        if self.inline_max_bytes > self.max_inline_setting {
            return Err(ConfigError::InlineDefaultAboveCeiling {
                inline_max_bytes: self.inline_max_bytes,
                max_inline_setting: self.max_inline_setting,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DatabaseLimits {
    /// Database connections per instance.
    pub db_max_connections: u32,
}

impl Default for DatabaseLimits {
    fn default() -> Self {
        Self {
            db_max_connections: 32,
        }
    }
}

impl DatabaseLimits {
    fn positive_limits(&self) -> [NamedLimit; 1] {
        [("db_max_connections", u64::from(self.db_max_connections))]
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        require_positive(&self.positive_limits())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct JobsConfig {
    pub enabled: bool,
    /// The least time between two maintenance runs.
    #[serde(
        rename = "maintenance_interval_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub maintenance_interval: Duration,
    /// How long a keyed write's result is replayed to a retry.
    #[serde(
        rename = "idempotency_retention_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub idempotency_retention: Duration,
    /// The least time between two runs of the delete worker (`object_deletes`).
    #[serde(
        rename = "object_delete_interval_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub object_delete_interval: Duration,
}

/// Each of the two jobs (maintenance and object deletes) holds one connection for its whole
/// run (its job lock), and they can run at the same time; a run needs one more for its queries.
const MIN_DB_CONNECTIONS_WITH_JOBS: u32 = 3;
const IDEMPOTENCY_RETENTION: Duration = Duration::from_secs(86_400);
const OBJECT_DELETE_INTERVAL: Duration = Duration::from_secs(60);

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            maintenance_interval: Duration::from_secs(300),
            idempotency_retention: IDEMPOTENCY_RETENTION,
            object_delete_interval: OBJECT_DELETE_INTERVAL,
        }
    }
}

impl JobsConfig {
    /// A zero period would make a job due at every check.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let intervals = [
            ("maintenance_interval_secs", self.maintenance_interval),
            ("object_delete_interval_secs", self.object_delete_interval),
        ];
        for (name, interval) in intervals {
            if interval.is_zero() {
                return Err(ConfigError::ZeroJobInterval(name));
            }
        }
        Ok(())
    }
}

/// The change feed (spec `docs/specs/2026-11-16-change-feed.md`, "Settings"). Env vars are
/// `MINDMOUNT_FEED__<KEY>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FeedConfig {
    /// Feeds one instance serves; one more is answered `503 unavailable`. 0 refuses every
    /// feed.
    pub max_connections: usize,
    /// Folders one feed may subscribe; one more is refused with `limit`.
    pub max_folders: usize,
    /// The time from the start of one check to the start of the next.
    #[serde(
        rename = "check_interval_ms",
        deserialize_with = "duration_from_millis"
    )]
    pub check_interval: Duration,
    /// Sent to the mount in `hello`: how long it keeps an unused folder subscribed.
    #[serde(rename = "idle_secs", deserialize_with = "duration_from_secs")]
    pub idle: Duration,
    /// Each feed lives a random time between these two, then reconnects, so feeds spread over
    /// instances again after a scale-out.
    #[serde(
        rename = "connection_age_min_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub connection_age_min: Duration,
    #[serde(
        rename = "connection_age_max_secs",
        deserialize_with = "duration_from_secs"
    )]
    pub connection_age_max: Duration,
    /// The most rows one check reads (`DEFAULT_CHECK_ROW_LIMIT`). A check that would read more
    /// takes a fresh snapshot and every connection starts over instead.
    pub check_row_limit: usize,
    /// How long one statement of a check may run. A check stuck on a lock fails, sends no
    /// cursor, and the next one retries from the same snapshot.
    #[serde(
        rename = "check_statement_timeout_ms",
        deserialize_with = "duration_from_millis"
    )]
    pub check_statement_timeout: Duration,
}

/// A check this far behind (about 50 s of 1,000 changes a second) would read its backlog in one
/// statement, which can pass the check's 1 s statement timeout; the failed check would retry
/// from the same snapshot with more rows each time. Starting every connection over from a fresh
/// snapshot costs each mount a few listings, on use, instead.
pub const DEFAULT_CHECK_ROW_LIMIT: usize = 50_000;

impl Default for FeedConfig {
    fn default() -> Self {
        Self {
            max_connections: 10_000,
            max_folders: 2_000,
            check_interval: Duration::from_millis(250),
            idle: Duration::from_secs(20),
            connection_age_min: Duration::from_secs(600),
            connection_age_max: Duration::from_secs(900),
            check_row_limit: DEFAULT_CHECK_ROW_LIMIT,
            check_statement_timeout: Duration::from_secs(1),
        }
    }
}

impl FeedConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.check_interval.is_zero() {
            return Err(ConfigError::ZeroFeedCheckInterval);
        }
        if self.connection_age_min > self.connection_age_max {
            return Err(ConfigError::FeedConnectionAgeRange);
        }
        if self.check_row_limit == 0 {
            return Err(ConfigError::ZeroFeedCheckRowLimit);
        }
        if self.check_statement_timeout.is_zero() {
            return Err(ConfigError::ZeroFeedCheckStatementTimeout);
        }
        Ok(())
    }
}

fn default_shutdown_drain() -> Duration {
    Duration::from_secs(5)
}

fn default_listen_addr() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 7070))
}

fn default_metrics_listen_addr() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 9464))
}

fn default_region() -> String {
    "us-east-1".to_owned()
}

fn default_prefix() -> String {
    "mindmount".to_owned()
}

impl Config {
    /// File first, then `MINDMOUNT_*` env vars (`__` separates nested keys).
    /// `MINDMOUNT_AUTH_MODE` is the documented single-underscore alias for `auth.mode`.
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
        config
            .validate()
            .map_err(|error| figment::Error::from(error.to_string()))?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.auth.validate()?;
        self.blobs.validate()?;
        self.limits.validate()?;
        self.jobs.validate()?;
        self.feed.validate()?;
        if self.jobs.enabled
            && self.limits.database.db_max_connections < MIN_DB_CONNECTIONS_WITH_JOBS
        {
            return Err(ConfigError::TooFewConnectionsForJobs);
        }
        Ok(())
    }
}

/// The `url` crate's serde support is not enabled here, so the value is parsed from a string.
fn deserialize_optional_url<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Url>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|value| Url::parse(&value).map_err(serde::de::Error::custom))
        .transpose()
}

impl BlobConfig {
    /// The endpoint as configured. `Url` writes an empty path as `/`, which would give
    /// `//bucket` in path-style requests, so that one `/` is dropped.
    pub fn endpoint_str(&self) -> Option<&str> {
        self.endpoint.as_ref().map(|url| match url.path() {
            "/" => url.as_str().strip_suffix('/').unwrap_or(url.as_str()),
            _ => url.as_str(),
        })
    }

    /// Object keys are `{prefix}/tenants/…`. A stored key must name its object exactly as
    /// object storage does, so the prefix must already be in its canonical form: no
    /// empty segments (leading, trailing or doubled `/`), no `.` or `..`, and nothing the
    /// store would percent-encode.
    pub fn validate(&self) -> Result<(), ConfigError> {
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
        Err(ConfigError::NonCanonicalBlobPrefix(self.prefix.clone()))
    }
}

#[cfg(test)]
#[allow(clippy::result_large_err)] // figment::Jail closures must return figment::Error
mod tests {
    use std::path::Path;

    use figment::Jail;

    use super::*;

    #[test]
    fn bounded_defaults_caps_and_never_returns_zero() {
        for (requested, default, max, expected) in [
            (None, 5_usize, 10, 5),
            (Some(20), 5, 10, 10),
            (Some(0), 5, 10, 1),
            (None, 5, 0, 1),
        ] {
            assert_eq!(
                bounded(requested, default, max),
                expected,
                "{requested:?} {default} {max}"
            );
        }
    }

    /// The env var suffix of a `limits` key: a nested table's dot becomes `__`.
    fn env_key(key: &str) -> String {
        key.replace('.', "__").to_uppercase()
    }

    const MINIMAL: &str = r#"
        database_url = "postgres://localhost/mindmount"
        [blobs]
        backend = "s3"
        bucket = "mindmount"
    "#;

    #[test]
    fn loads_file_with_defaults() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.auth.mode, AuthMode::Jwt);
            assert_eq!(config.limits.tenant_defaults.inline_max_bytes, 262_144);
            assert_eq!(config.limits.upload.max_file_bytes, 5 * 1024 * 1024 * 1024);
            assert_eq!(config.limits.history.max_restore_files, 1_000);
            assert_eq!(config.blobs.prefix, "mindmount");
            assert_eq!(config.listen_addr.port(), 7070);
            assert_eq!(config.metrics_listen_addr.port(), 9464);
            Ok(())
        });
    }

    #[test]
    fn shutdown_drain_secs_defaults_to_5_and_reads_its_env_var() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.shutdown_drain, Duration::from_secs(5));
            jail.set_env("MINDMOUNT_SHUTDOWN_DRAIN_SECS", "0");
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.shutdown_drain, Duration::ZERO);
            Ok(())
        });
    }

    #[test]
    fn env_overrides_file() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            jail.set_env("MINDMOUNT_AUTH_MODE", "none");
            jail.set_env("MINDMOUNT_BLOBS__BUCKET", "other");
            jail.set_env("MINDMOUNT_LIMITS__LIST_MAX", "50");
            jail.set_env("MINDMOUNT_METRICS_LISTEN_ADDR", "127.0.0.1:9999");
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.metrics_listen_addr.port(), 9999);
            assert_eq!(config.auth.mode, AuthMode::None);
            assert_eq!(config.blobs.bucket, "other");
            assert_eq!(config.limits.listing.list_max, 50);
            Ok(())
        });
    }

    /// Every `limits.*` key, each set to a distinct value, lands in its own field.
    #[test]
    fn every_limits_env_key_sets_its_field() {
        const KEYS: [&str; 36] = [
            "max_file_bytes",
            "inline_max_bytes",
            "edit_blob_max_bytes",
            "read_batch_max_bytes",
            "list_max",
            "large_upload_concurrency",
            "upload_part_bytes",
            "upload_parts_in_flight",
            "max_link_hops",
            "metadata_header_max_bytes",
            "context_header_max_bytes",
            "presign_ttl_secs",
            "max_inline_setting",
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
            "body_idle_timeout_secs",
            "upload_slot_wait_secs",
            "buffered_body_concurrency",
            "buffered_body_wait_secs",
            "max_subtree_nodes",
            "history.max_restore_files",
        ];
        const FIRST_VALUE: usize = 101;
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            for (offset, key) in KEYS.iter().enumerate() {
                let value = FIRST_VALUE + offset;
                jail.set_env(format!("MINDMOUNT_LIMITS__{}", env_key(key)), value);
            }
            let limits = Config::load(Some(Path::new("mindmount.toml")))?.limits;
            assert_eq!(limits.upload.max_file_bytes, 101);
            assert_eq!(limits.tenant_defaults.inline_max_bytes, 102);
            assert_eq!(limits.upload.edit_blob_max_bytes, 103);
            assert_eq!(limits.batch.read_batch_max_bytes, 104);
            assert_eq!(limits.listing.list_max, 105);
            assert_eq!(limits.upload.large_upload_concurrency, 106);
            assert_eq!(limits.upload.upload_part_bytes, 107);
            assert_eq!(limits.upload.upload_parts_in_flight, 108);
            assert_eq!(limits.links.max_link_hops, 109);
            assert_eq!(limits.metadata.metadata_header_max_bytes, 110);
            assert_eq!(limits.metadata.context_header_max_bytes, 111);
            assert_eq!(limits.upload.presign_ttl, Duration::from_secs(112));
            assert_eq!(limits.tenant_defaults.max_inline_setting, 113);
            assert_eq!(limits.metadata.metadata_max_bytes, 114);
            assert_eq!(limits.batch.batch_max_paths, 115);
            assert_eq!(limits.search.search_link_depth, 116);
            assert_eq!(limits.search.search_max_scopes, 117);
            assert_eq!(limits.search.glob_max, 118);
            assert_eq!(limits.search.glob_default, 119);
            assert_eq!(limits.search.search_time_budget, Duration::from_millis(120));
            assert_eq!(limits.search.grep_max, 121);
            assert_eq!(limits.search.grep_default, 122);
            assert_eq!(limits.search.grep_max_scan_bytes, 123);
            assert_eq!(limits.search.grep_max_context, 124);
            assert_eq!(limits.search.regex_size_limit, 125);
            assert_eq!(limits.listing.tree_default_depth, 126);
            assert_eq!(limits.listing.tree_max_depth, 127);
            assert_eq!(limits.listing.tree_per_dir, 128);
            assert_eq!(limits.listing.tree_max_entries, 129);
            assert_eq!(limits.database.db_max_connections, 130);
            assert_eq!(limits.upload.body_idle_timeout, Duration::from_secs(131));
            assert_eq!(limits.upload.upload_slot_wait, Duration::from_secs(132));
            assert_eq!(limits.batch.buffered_body_concurrency, 133);
            assert_eq!(limits.batch.buffered_body_wait, Duration::from_secs(134));
            assert_eq!(limits.listing.max_subtree_nodes, 135);
            assert_eq!(limits.history.max_restore_files, 136);
            Ok(())
        });
    }

    /// Representative keys (not all of them) parse from the config file like the env vars.
    #[test]
    fn limits_file_keys_set_their_fields() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "mindmount.toml",
                &format!(
                    "{MINIMAL}\n[limits]\nmax_link_hops = 3\nsearch_time_budget_ms = 250\npresign_ttl_secs = 60\ndb_max_connections = 7\n[limits.history]\nmax_restore_files = 5\n"
                ),
            )?;
            let limits = Config::load(Some(Path::new("mindmount.toml")))?.limits;
            assert_eq!(limits.links.max_link_hops, 3);
            assert_eq!(limits.search.search_time_budget, Duration::from_millis(250));
            assert_eq!(limits.upload.presign_ttl, Duration::from_secs(60));
            assert_eq!(limits.database.db_max_connections, 7);
            assert_eq!(limits.history.max_restore_files, 5);
            Ok(())
        });
    }

    #[test]
    fn limits_that_must_be_positive_are_validated() {
        // A literal list, not the groups' own `positive_limits()`: a limit left out of its
        // group's list must fail here.
        const POSITIVE: [&str; 24] = [
            "max_file_bytes",
            "upload_part_bytes",
            "upload_parts_in_flight",
            "large_upload_concurrency",
            "presign_ttl_secs",
            "body_idle_timeout_secs",
            "upload_slot_wait_secs",
            "read_batch_max_bytes",
            "batch_max_paths",
            "buffered_body_concurrency",
            "buffered_body_wait_secs",
            "list_max",
            "tree_max_depth",
            "tree_max_entries",
            "max_subtree_nodes",
            "search_max_scopes",
            "glob_max",
            "grep_max",
            "regex_size_limit",
            "grep_max_scan_bytes",
            "metadata_max_bytes",
            "max_inline_setting",
            "db_max_connections",
            "history.max_restore_files",
        ];
        for limit in POSITIVE {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env(format!("MINDMOUNT_LIMITS__{}", env_key(limit)), "0");
                let error = Config::load(Some(Path::new("mindmount.toml")))
                    .expect_err("a zero limit is rejected");
                assert!(error.to_string().contains(limit), "{limit}: {error}");
                Ok(())
            });
        }
        assert!(Limits::default().validate().is_ok());
    }

    #[test]
    fn max_file_bytes_beyond_ten_thousand_parts_is_refused() {
        let limit = MAX_FILE_BYTES_CEILING;
        for (max_file_bytes, accepted) in [(limit, true), (limit + 1, false)] {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env("MINDMOUNT_LIMITS__MAX_FILE_BYTES", max_file_bytes);
                let loaded = Config::load(Some(Path::new("mindmount.toml")));
                if accepted {
                    loaded?;
                } else {
                    let message = loaded.expect_err("a limit beyond 10,000 parts").to_string();
                    assert!(
                        message.contains(&max_file_bytes.to_string())
                            && message.contains(&limit.to_string()),
                        "{message}"
                    );
                }
                Ok(())
            });
        }
    }

    #[test]
    fn an_inline_default_above_the_ceiling_is_rejected() {
        for (inline, ceiling, accepted) in [("2000", "1000", false), ("1000", "1000", true)] {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env("MINDMOUNT_LIMITS__INLINE_MAX_BYTES", inline);
                jail.set_env("MINDMOUNT_LIMITS__MAX_INLINE_SETTING", ceiling);
                let loaded = Config::load(Some(Path::new("mindmount.toml")));
                if accepted {
                    loaded?;
                } else {
                    let error = loaded.expect_err("a default above the ceiling is rejected");
                    let message = error.to_string();
                    assert!(
                        message.contains("limits.inline_max_bytes")
                            && message.contains("limits.max_inline_setting"),
                        "{message}"
                    );
                }
                Ok(())
            });
        }
    }

    #[test]
    fn non_canonical_blob_prefixes_are_rejected() {
        for prefix in [
            "",
            "/x",
            "mindmount/",
            "a//b",
            ".",
            "a/../b",
            "a b",
            "a%2F",
            "ä",
        ] {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env("MINDMOUNT_BLOBS__PREFIX", prefix);
                let error = Config::load(Some(Path::new("mindmount.toml")))
                    .expect_err("a non-canonical prefix is rejected");
                assert!(
                    error.to_string().contains("blobs.prefix"),
                    "{prefix:?}: {error}"
                );
                Ok(())
            });
        }
        for prefix in ["mindmount", "a/b.c/d_e-1"] {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env("MINDMOUNT_BLOBS__PREFIX", prefix);
                let config = Config::load(Some(Path::new("mindmount.toml")))?;
                assert_eq!(config.blobs.prefix, prefix);
                Ok(())
            });
        }
    }

    #[test]
    fn a_zero_job_interval_is_rejected() {
        for key in ["maintenance_interval_secs", "object_delete_interval_secs"] {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env(format!("MINDMOUNT_JOBS__{}", key.to_uppercase()), "0");
                let error = Config::load(Some(Path::new("mindmount.toml")))
                    .expect_err("a zero interval is rejected");
                assert!(
                    error.to_string().contains(&format!("jobs.{key}")),
                    "{error}"
                );
                Ok(())
            });
        }
        assert!(JobsConfig::default().validate().is_ok());
    }

    #[test]
    fn feed_settings_default_to_the_spec_and_read_their_env_vars() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            let feed = Config::load(Some(Path::new("mindmount.toml")))?.feed;
            assert_eq!(feed.max_connections, 10_000);
            assert_eq!(feed.max_folders, 2_000);
            assert_eq!(feed.check_interval, Duration::from_millis(250));
            assert_eq!(feed.idle, Duration::from_secs(20));
            assert_eq!(feed.connection_age_min, Duration::from_secs(600));
            assert_eq!(feed.connection_age_max, Duration::from_secs(900));
            assert_eq!(feed.check_row_limit, 50_000);
            assert_eq!(feed.check_statement_timeout, Duration::from_secs(1));

            for (key, value) in [
                ("MAX_CONNECTIONS", "0"),
                ("MAX_FOLDERS", "7"),
                ("CHECK_INTERVAL_MS", "50"),
                ("IDLE_SECS", "3"),
                ("CONNECTION_AGE_MIN_SECS", "1"),
                ("CONNECTION_AGE_MAX_SECS", "2"),
                ("CHECK_ROW_LIMIT", "9"),
                ("CHECK_STATEMENT_TIMEOUT_MS", "100"),
            ] {
                jail.set_env(format!("MINDMOUNT_FEED__{key}"), value);
            }
            let feed = Config::load(Some(Path::new("mindmount.toml")))?.feed;
            assert_eq!(feed.max_connections, 0);
            assert_eq!(feed.max_folders, 7);
            assert_eq!(feed.check_interval, Duration::from_millis(50));
            assert_eq!(feed.idle, Duration::from_secs(3));
            assert_eq!(feed.connection_age_min, Duration::from_secs(1));
            assert_eq!(feed.connection_age_max, Duration::from_secs(2));
            assert_eq!(feed.check_row_limit, 9);
            assert_eq!(feed.check_statement_timeout, Duration::from_millis(100));
            Ok(())
        });
    }

    #[test]
    fn a_zero_feed_interval_or_row_limit_or_an_inverted_age_range_is_rejected() {
        for (key, value, expected) in [
            ("CHECK_INTERVAL_MS", "0", "feed.check_interval_ms"),
            ("CHECK_ROW_LIMIT", "0", "feed.check_row_limit"),
            (
                "CHECK_STATEMENT_TIMEOUT_MS",
                "0",
                "feed.check_statement_timeout_ms",
            ),
            (
                "CONNECTION_AGE_MIN_SECS",
                "901",
                "feed.connection_age_min_secs",
            ),
        ] {
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env(format!("MINDMOUNT_FEED__{key}"), value);
                let error = Config::load(Some(Path::new("mindmount.toml")))
                    .expect_err("the setting is rejected");
                assert!(error.to_string().contains(expected), "{error}");
                Ok(())
            });
        }
    }

    #[test]
    fn too_few_connections_for_jobs_are_rejected() {
        let load = |connections: &str, jobs_enabled: &str| {
            let mut result = None;
            Jail::expect_with(|jail| {
                jail.create_file("mindmount.toml", MINIMAL)?;
                jail.set_env("MINDMOUNT_LIMITS__DB_MAX_CONNECTIONS", connections);
                jail.set_env("MINDMOUNT_JOBS__ENABLED", jobs_enabled);
                result = Some(Config::load(Some(Path::new("mindmount.toml"))));
                Ok(())
            });
            result.expect("the closure ran")
        };
        let error = load("2", "true").expect_err("2 connections cannot run the jobs");
        let message = error.to_string();
        assert!(message.contains("limits.db_max_connections"), "{message}");
        assert!(message.contains("jobs.enabled"), "{message}");
        assert!(load("2", "false").is_ok());
        assert!(load("3", "true").is_ok());
    }

    #[test]
    fn an_issuer_with_both_a_public_key_file_and_a_jwks_url_is_rejected() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "mindmount.toml",
                &format!(
                    r#"{MINIMAL}
                    [[auth.issuers]]
                    issuer = "https://issuer.test"
                    audience = "mindmount"
                    public_key_file = "issuer.pub"
                    jwks_url = "https://issuer.test/jwks.json"
                    "#
                ),
            )?;
            let error = Config::load(Some(Path::new("mindmount.toml")))
                .expect_err("two key sources for one issuer are rejected");
            let message = error.to_string();
            assert!(message.contains("public_key_file"), "{message}");
            assert!(message.contains("jwks_url"), "{message}");
            Ok(())
        });
    }

    /// The key names an operator writes today in a config file.
    #[test]
    fn todays_config_keys_still_load() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "mindmount.toml",
                &format!(
                    r#"{MINIMAL}
                    endpoint = "http://localhost:9000"
                    [auth]
                    allow_hs256 = true
                    [[auth.issuers]]
                    issuer = "https://a.test"
                    audience = "mindmount"
                    public_key_file = "a.pub"
                    [[auth.issuers]]
                    issuer = "https://b.test"
                    audience = "mindmount"
                    jwks_url = "https://b.test/jwks.json"
                    [[auth.issuers]]
                    issuer = "https://c.test"
                    audience = "mindmount"
                    hs256_secret_env = "C_SECRET"
                    [jobs]
                    enabled = false
                    maintenance_interval_secs = 7
                    idempotency_retention_secs = 10
                    object_delete_interval_secs = 20
                    "#
                ),
            )?;
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.auth.issuers.len(), 3);
            assert!(!config.jobs.enabled);
            assert_eq!(config.jobs.maintenance_interval, Duration::from_secs(7));
            assert_eq!(config.jobs.idempotency_retention, Duration::from_secs(10));
            assert_eq!(config.jobs.object_delete_interval, Duration::from_secs(20));
            assert!(matches!(
                config.auth.issuers[0].keys,
                IssuerKeys::PublicKeyFile(_)
            ));
            assert!(matches!(config.auth.issuers[1].keys, IssuerKeys::Jwks(_)));
            assert!(matches!(
                config.auth.issuers[2].keys,
                IssuerKeys::Hs256Env(_)
            ));
            assert_eq!(config.blobs.endpoint_str(), Some("http://localhost:9000"));
            jail.set_env("MINDMOUNT_BLOBS__ENDPOINT", "http://h/p/");
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
            assert_eq!(config.blobs.endpoint_str(), Some("http://h/p/"));
            Ok(())
        });
    }

    fn load_issuers(issuers: &str, allow_hs256: bool) -> figment::Error {
        let mut error = None;
        Jail::expect_with(|jail| {
            jail.create_file(
                "mindmount.toml",
                &format!("{MINIMAL}\n[auth]\nallow_hs256 = {allow_hs256}\n{issuers}"),
            )?;
            error = Config::load(Some(Path::new("mindmount.toml"))).err();
            Ok(())
        });
        error.expect("the config is rejected")
    }

    #[test]
    fn an_issuer_without_a_key_source_is_rejected_at_load() {
        let error = load_issuers(
            "[[auth.issuers]]\nissuer = \"https://x.test\"\naudience = \"mindmount\"\n",
            false,
        );
        assert!(error.to_string().contains("https://x.test"), "{error}");
        assert!(error.to_string().contains("hs256_secret_env"), "{error}");
    }

    #[test]
    fn an_hs256_issuer_needs_allow_hs256_at_load() {
        let error = load_issuers(
            "[[auth.issuers]]\nissuer = \"https://x.test\"\naudience = \"mindmount\"\nhs256_secret_env = \"S\"\n",
            false,
        );
        assert!(error.to_string().contains("allow_hs256"), "{error}");
    }

    #[test]
    fn a_blob_endpoint_that_is_not_a_url_is_rejected_at_load() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            jail.set_env("MINDMOUNT_BLOBS__ENDPOINT", "not a url");
            let error = Config::load(Some(Path::new("mindmount.toml")))
                .expect_err("an endpoint that is not a URL is rejected");
            // Figment names a key from the environment in upper case.
            assert!(
                error.to_string().to_lowercase().contains("blobs.endpoint"),
                "{error}"
            );
            Ok(())
        });
    }

    #[test]
    fn loads_from_env_only() {
        Jail::expect_with(|jail| {
            jail.set_env("MINDMOUNT_DATABASE_URL", "postgres://x/y");
            jail.set_env("MINDMOUNT_BLOBS__BACKEND", "s3");
            jail.set_env("MINDMOUNT_BLOBS__BUCKET", "b");
            let config = Config::load(None)?;
            assert_eq!(config.database_url, "postgres://x/y");
            Ok(())
        });
    }

    #[test]
    fn debug_output_never_shows_the_database_url() {
        Jail::expect_with(|jail| {
            jail.create_file("mindmount.toml", MINIMAL)?;
            jail.set_env(
                "MINDMOUNT_DATABASE_URL",
                "postgres://app:s3cret-password@db.internal/mindmount?password=s3cret-query",
            );
            let config = Config::load(Some(Path::new("mindmount.toml")))?;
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
