use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use mindmount_proto::path::FsPath;
use serde::Deserialize;

use crate::names::NamePatterns;

pub const DEFAULT_ATTR_TTL: Duration = Duration::from_secs(1);
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(1);
pub const DEFAULT_METADATA_FRESHNESS: Duration = Duration::from_secs(1);
pub const DEFAULT_CACHE_CAPACITY_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_WHOLE_FILE_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Ranges fetched ahead of a sequential reader.
pub const DEFAULT_READ_AHEAD_RANGES: usize = 4;
pub const DEFAULT_PREFETCH_INLINE_MAX_BYTES: u64 = 64 * 1024;
pub const DEFAULT_MAX_IN_FLIGHT: usize = 64;
pub const DEFAULT_SHUTDOWN_FLUSH_DEADLINE: Duration = Duration::from_secs(20);
pub const DEFAULT_ERROR_LOG_CAPACITY: usize = 100;
/// How long the first queued entry waits for company before a batch is sent (0: no window).
pub const DEFAULT_GROUP_COMMIT_WINDOW: Duration = Duration::from_millis(10);
pub const DEFAULT_RECURSIVE_WINDOW: Duration = Duration::from_secs(2);
pub const DEFAULT_RECURSIVE_MIN_OPENDIRS: usize = 3;
/// Subtree reads longer than this many pages are abandoned.
pub const DEFAULT_SUBTREE_MAX_PAGES: usize = 50;
/// How long a file has had no write before the NFS backend saves it: NFS has no `close`.
pub const DEFAULT_NFS_SAVE_IDLE: Duration = Duration::from_millis(1000);
/// The server's largest file (spec "Writing": 5 GiB); larger writes fail locally with `EFBIG`.
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Why a `--config` setting was refused. Each message names the TOML key.
#[derive(Debug)]
pub enum ConfigError {
    /// The setting must be greater than 0.
    Zero(&'static str),
    /// A pattern of `rejected_names`, `local_only_names` or `immediate_claim_names` is not a valid
    /// glob.
    NamePattern(globset::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Zero(setting) => write!(f, "{setting} must be greater than 0"),
            ConfigError::NamePattern(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for ConfigError {
    // `NamePattern` shows the glob error as its own text, so the glob error is not listed
    // again as a cause (the CLI would print it twice).
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::NamePattern(error) => std::error::Error::source(error),
            ConfigError::Zero(_) => None,
        }
    }
}

impl From<globset::Error> for ConfigError {
    fn from(error: globset::Error) -> Self {
        ConfigError::NamePattern(error)
    }
}

/// How the mount reaches the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Fuse,
    Nfs,
}

/// The operating system the mount runs on (it is built only for Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    MacOs,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }
}

impl Backend {
    /// FUSE is Linux only, and macOS has no FUSE of its own to rely on.
    pub fn default_for(os: Os) -> Backend {
        match os {
            Os::Linux => Backend::Fuse,
            Os::MacOs => Backend::Nfs,
        }
    }
}

/// The user and group shown as every entry's owner (the workload's user).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryOwner {
    pub uid: u32,
    pub gid: u32,
}

/// The calling process's user and group (the default owner shown for entries).
#[cfg(unix)]
pub fn process_owner() -> EntryOwner {
    // SAFETY: getuid/getgid cannot fail and have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    EntryOwner { uid, gid }
}

/// Everything `MountCore` needs to know. Built by the CLI from flags and an optional TOML file.
#[derive(Debug, Clone)]
pub struct MountConfig {
    /// The server path shown at the mount point.
    pub root: FsPath,
    pub read_only: bool,
    pub owner: EntryOwner,
    pub attr_ttl: Duration,
    pub negative_ttl: Duration,
    pub metadata_freshness: Duration,
    /// Parent folder for this mount's own `mount-<random>/` work folder (content cache and
    /// write buffers). Shared safely by several mounts; never wiped (see "Concurrency model").
    pub cache_dir: PathBuf,
    pub cache_capacity_bytes: u64,
    pub whole_file_max_bytes: u64,
    /// Ranges fetched ahead of a sequential reader of a large file (0: none).
    pub read_ahead_ranges: usize,
    pub prefetch_inline_max_bytes: u64,
    pub max_in_flight: usize,
    pub shutdown_flush_deadline: Duration,
    pub error_log_capacity: usize,
    pub recursive_window: Duration,
    pub recursive_min_opendirs: usize,
    pub subtree_max_pages: usize,
    pub rejected_names: NamePatterns,
    /// Whether the mount notes when a folder's names change (`MetaCache::names_changed_at`).
    /// Only the NFS backend reads the notes, for its folder times; set by `use_backend`.
    pub note_folder_changes: bool,
    /// New entries with these names, or below a folder with one, stay on this mount only.
    pub local_only_names: NamePatterns,
    /// How long a file has had no write before the NFS backend saves it.
    pub nfs_save_idle: Duration,
    /// How long the first queued entry waits for company before the sender builds a batch;
    /// zero sends as soon as no batch is in flight.
    pub group_commit_window: Duration,
    /// Exclusive creates of these names are claimed on the server at once, not queued.
    pub immediate_claim_names: NamePatterns,
    /// Shown in the status file (server URL); informational.
    pub server_label: String,
    /// Read only to report the token's expiry in the status file.
    pub token_file: Option<PathBuf>,
}

impl MountConfig {
    pub fn new(root: FsPath, cache_dir: PathBuf, owner: EntryOwner) -> Self {
        Self {
            root,
            read_only: false,
            owner,
            attr_ttl: DEFAULT_ATTR_TTL,
            negative_ttl: DEFAULT_NEGATIVE_TTL,
            metadata_freshness: DEFAULT_METADATA_FRESHNESS,
            cache_dir,
            cache_capacity_bytes: DEFAULT_CACHE_CAPACITY_BYTES,
            whole_file_max_bytes: DEFAULT_WHOLE_FILE_MAX_BYTES,
            read_ahead_ranges: DEFAULT_READ_AHEAD_RANGES,
            prefetch_inline_max_bytes: DEFAULT_PREFETCH_INLINE_MAX_BYTES,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            shutdown_flush_deadline: DEFAULT_SHUTDOWN_FLUSH_DEADLINE,
            error_log_capacity: DEFAULT_ERROR_LOG_CAPACITY,
            recursive_window: DEFAULT_RECURSIVE_WINDOW,
            recursive_min_opendirs: DEFAULT_RECURSIVE_MIN_OPENDIRS,
            subtree_max_pages: DEFAULT_SUBTREE_MAX_PAGES,
            rejected_names: NamePatterns::default_rejected(),
            note_folder_changes: false,
            local_only_names: NamePatterns::default(),
            nfs_save_idle: DEFAULT_NFS_SAVE_IDLE,
            group_commit_window: DEFAULT_GROUP_COMMIT_WINDOW,
            immediate_claim_names: NamePatterns::default_immediate_claim(),
            server_label: String::new(),
            token_file: None,
        }
    }

    /// Sets the backend's defaults: its `local_only_names`, and whether folder changes are
    /// noted. Called before `apply`, so a `local_only_names` setting still wins.
    pub fn use_backend(&mut self, backend: Backend) {
        self.note_folder_changes = backend == Backend::Nfs;
        self.local_only_names = match backend {
            Backend::Fuse => NamePatterns::default(),
            Backend::Nfs => NamePatterns::default_local_only_nfs(),
        };
    }

    /// Applies a TOML `--config` file. A value that would break the mount is refused, naming
    /// its key; the other values are taken as given (each field of `MountSettings` says what
    /// 0 means).
    pub fn apply(&mut self, settings: MountSettings) -> Result<(), ConfigError> {
        if let Some(ms) = settings.attr_ttl_ms {
            self.attr_ttl = Duration::from_millis(greater_than_zero("attr_ttl_ms", ms)?);
        }
        if let Some(ms) = settings.negative_ttl_ms {
            self.negative_ttl = Duration::from_millis(ms);
        }
        if let Some(ms) = settings.metadata_freshness_ms {
            self.metadata_freshness =
                Duration::from_millis(greater_than_zero("metadata_freshness_ms", ms)?);
        }
        if let Some(bytes) = settings.cache_capacity_bytes {
            self.cache_capacity_bytes = bytes;
        }
        if let Some(bytes) = settings.whole_file_max_bytes {
            self.whole_file_max_bytes = bytes;
        }
        if let Some(ranges) = settings.read_ahead_ranges {
            self.read_ahead_ranges = ranges;
        }
        if let Some(n) = settings.max_in_flight {
            self.max_in_flight = n.max(1);
        }
        if let Some(secs) = settings.shutdown_flush_deadline_secs {
            self.shutdown_flush_deadline = Duration::from_secs(secs);
        }
        if let Some(patterns) = settings.rejected_names {
            self.rejected_names = NamePatterns::new(&patterns)?;
        }
        if let Some(patterns) = settings.local_only_names {
            self.local_only_names = NamePatterns::new(&patterns)?;
        }
        if let Some(ms) = settings.nfs_save_idle_ms {
            self.nfs_save_idle = Duration::from_millis(greater_than_zero("nfs_save_idle_ms", ms)?);
        }
        if let Some(ms) = settings.group_commit_window_ms {
            self.group_commit_window = Duration::from_millis(ms);
        }
        if let Some(patterns) = settings.immediate_claim_names {
            self.immediate_claim_names = NamePatterns::new(&patterns)?;
        }
        Ok(())
    }
}

fn greater_than_zero(setting: &'static str, value: u64) -> Result<u64, ConfigError> {
    if value == 0 {
        return Err(ConfigError::Zero(setting));
    }
    Ok(value)
}

/// The optional `--config` TOML file. Every field is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountSettings {
    /// Above 0: TTL 0 made `ls -l` on 20k entries take 100k requests in the spike.
    pub attr_ttl_ms: Option<u64>,
    /// 0: "not found" is not cached by the kernel.
    pub negative_ttl_ms: Option<u64>,
    /// Above 0, for the same reason as `attr_ttl_ms`.
    pub metadata_freshness_ms: Option<u64>,
    /// 0: nothing is kept in the content cache.
    pub cache_capacity_bytes: Option<u64>,
    /// 0: every non-empty file is read by ranges.
    pub whole_file_max_bytes: Option<u64>,
    /// 0: no read-ahead.
    pub read_ahead_ranges: Option<usize>,
    /// 0 counts as 1: at least one request must be able to go out.
    pub max_in_flight: Option<usize>,
    /// 0: dirty buffers get no time to upload when the mount stops.
    pub shutdown_flush_deadline_secs: Option<u64>,
    pub rejected_names: Option<Vec<String>>,
    /// Replaces the backend's default list; an empty list keeps everything on the server.
    pub local_only_names: Option<Vec<String>>,
    /// Above 0: a zero idle time would save a file between two writes of one program.
    pub nfs_save_idle_ms: Option<u64>,
    /// 0: no window; the sender sends as soon as no batch is in flight.
    pub group_commit_window_ms: Option<u64>,
    pub immediate_claim_names: Option<Vec<String>>,
    /// Hides the mount's start, stop and save-report lines. Read by the CLI's logging setup,
    /// not by the mount.
    pub quiet: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::DEFAULT_LOCAL_ONLY_NAMES_NFS;

    const TEST_OWNER: EntryOwner = EntryOwner {
        uid: 1000,
        gid: 1000,
    };

    fn config() -> MountConfig {
        MountConfig::new(FsPath::root(), PathBuf::from("/tmp/x"), TEST_OWNER)
    }

    #[test]
    fn defaults_match_the_spec() {
        let c = config();
        assert_eq!(c.attr_ttl, Duration::from_secs(1));
        assert_eq!(c.negative_ttl, Duration::from_secs(1));
        assert_eq!(c.cache_capacity_bytes, 1 << 30);
        assert_eq!(c.whole_file_max_bytes, 8 << 20);
        assert_eq!(c.read_ahead_ranges, 4);
        assert_eq!(c.max_in_flight, 64);
        assert_eq!(c.shutdown_flush_deadline, Duration::from_secs(20));
        assert_eq!(c.error_log_capacity, 100);
    }

    #[test]
    fn settings_override_and_reject_zero_ttl() {
        let mut c = config();
        c.apply(MountSettings {
            attr_ttl_ms: Some(500),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.attr_ttl, Duration::from_millis(500));
        let refused = c
            .apply(MountSettings {
                attr_ttl_ms: Some(0),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(refused, ConfigError::Zero("attr_ttl_ms")));
        assert_eq!(refused.to_string(), "attr_ttl_ms must be greater than 0");
    }

    #[test]
    fn a_bad_rejected_names_pattern_keeps_the_glob_error() {
        let glob_error = NamePatterns::new(&["a[".to_owned()]).unwrap_err();
        let refused = config()
            .apply(MountSettings {
                rejected_names: Some(vec!["a[".to_owned()]),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(refused, ConfigError::NamePattern(_)));
        assert_eq!(refused.to_string(), glob_error.to_string());
    }

    #[test]
    fn a_window_of_zero_is_accepted() {
        let mut c = config();
        assert_eq!(c.group_commit_window, Duration::from_millis(10));
        let settings = toml_from_str("group_commit_window_ms = 0").unwrap();
        c.apply(settings).unwrap();
        assert_eq!(c.group_commit_window, Duration::ZERO);
    }

    #[test]
    fn immediate_claim_names_default_is_lock_files() {
        let mut c = config();
        assert_eq!(c.immediate_claim_names.patterns(), ["*.lock"]);
        assert!(c.immediate_claim_names.matches("index.lock"));
        assert!(!c.immediate_claim_names.matches("index.txt"));
        let settings = toml_from_str(r#"immediate_claim_names = ["*.pid"]"#).unwrap();
        c.apply(settings).unwrap();
        assert!(c.immediate_claim_names.matches("a.pid"));
        assert!(!c.immediate_claim_names.matches("a.lock"));
    }

    #[test]
    fn use_backend_nfs_sets_the_macos_names() {
        let mut c = config();
        c.use_backend(Backend::Nfs);
        assert!(c.note_folder_changes);
        assert_eq!(c.local_only_names.patterns(), DEFAULT_LOCAL_ONLY_NAMES_NFS);
        assert!(c.local_only_names.matches("._report.md"));
        assert!(!c.local_only_names.matches("report.md"));
    }

    #[test]
    fn use_backend_fuse_keeps_local_only_empty() {
        let mut c = config();
        c.use_backend(Backend::Nfs);
        c.use_backend(Backend::Fuse);
        assert!(!c.note_folder_changes);
        assert!(c.local_only_names.patterns().is_empty());
        assert!(!c.local_only_names.matches(".DS_Store"));
    }

    #[test]
    fn settings_override_local_only_names() {
        let mut c = config();
        c.use_backend(Backend::Nfs);
        c.apply(toml_from_str(r#"local_only_names = ["*.tmp"]"#).unwrap())
            .unwrap();
        assert!(c.local_only_names.matches("a.tmp"));
        assert!(!c.local_only_names.matches(".DS_Store"));
    }

    #[test]
    fn zero_nfs_save_idle_is_refused() {
        let mut c = config();
        assert_eq!(c.nfs_save_idle, Duration::from_millis(1000));
        c.apply(toml_from_str("nfs_save_idle_ms = 250").unwrap())
            .unwrap();
        assert_eq!(c.nfs_save_idle, Duration::from_millis(250));
        let refused = c
            .apply(toml_from_str("nfs_save_idle_ms = 0").unwrap())
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "nfs_save_idle_ms must be greater than 0"
        );
    }

    #[test]
    fn backend_defaults_per_os() {
        assert_eq!(Backend::default_for(Os::Linux), Backend::Fuse);
        assert_eq!(Backend::default_for(Os::MacOs), Backend::Nfs);
    }

    #[test]
    fn settings_reject_unknown_keys() {
        assert!(toml_from_str("attr_ttl = 5").is_err());
    }

    fn toml_from_str(text: &str) -> Result<MountSettings, String> {
        // `toml` is a dev-dependency only for this test; the CLI parses the file.
        toml::from_str(text).map_err(|e| e.to_string())
    }
}
