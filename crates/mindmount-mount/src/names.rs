use globset::{Glob, GlobSet, GlobSetBuilder};
use mindmount_proto::path::FsPath;

/// Cache folders and editor scratch files. Matched against each name of a new
/// path below the mount root (spec "Rejected names").
pub const DEFAULT_REJECTED_NAMES: &[&str] = &[
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".cache",
    "*.swp",
    "*.swo",
    "*~",
    ".#*",
    "4913",
];

/// Names whose exclusive create claims the name on the server at once instead of joining the
/// group-commit queue: lock files are the way programs take a lock, and they need the answer.
pub const DEFAULT_IMMEDIATE_CLAIM_NAMES: &[&str] = &["*.lock"];

/// What macOS writes on its own (Finder, Spotlight, resource forks) and that has no place on
/// the server. The default of `local_only_names` on the `nfs` backend.
pub const DEFAULT_LOCAL_ONLY_NAMES_NFS: &[&str] = &[
    ".DS_Store",
    "._*",
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    ".TemporaryItems",
    ".apdisk",
    ".VolumeIcon.icns",
];

/// The name reserved for the status folder at the mount root.
pub const STATUS_DIR_NAME: &str = ".mindmount";
/// The folder below the status folder that the text of a link outside the mount root points
/// into. Nothing is ever found below the status folder, so such a link always dangles on the
/// host (spec "Links").
pub const OUTSIDE_ROOT_DIR_NAME: &str = "outside-root";
/// Linux `NAME_MAX`.
pub const MAX_NAME_BYTES_U32: u32 = 255;
pub const MAX_NAME_BYTES: usize = MAX_NAME_BYTES_U32 as usize;

/// A list of name globs, matched against one name at a time. Used for the rejected names and
/// for the names whose exclusive create is claimed at once (group commit).
#[derive(Debug, Clone, Default)]
pub struct NamePatterns {
    patterns: Vec<String>,
    set: GlobSet,
}

impl NamePatterns {
    pub fn new(patterns: &[impl AsRef<str>]) -> Result<Self, globset::Error> {
        let mut builder = GlobSetBuilder::new();
        for pattern in patterns {
            builder.add(Glob::new(pattern.as_ref())?);
        }
        Ok(Self {
            patterns: patterns.iter().map(|p| p.as_ref().to_owned()).collect(),
            set: builder.build()?,
        })
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn matches(&self, name: &str) -> bool {
        self.set.is_match(name)
    }
}

impl NamePatterns {
    pub fn default_rejected() -> Self {
        Self::new(DEFAULT_REJECTED_NAMES).expect("default patterns are valid globs")
    }

    pub fn default_local_only_nfs() -> Self {
        Self::new(DEFAULT_LOCAL_ONLY_NAMES_NFS).expect("default patterns are valid globs")
    }

    pub fn default_immediate_claim() -> Self {
        Self::new(DEFAULT_IMMEDIATE_CLAIM_NAMES).expect("default patterns are valid globs")
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum NameCheck {
    Allowed,
    /// The name, or a folder above it below the mount root, matches a rejected pattern.
    Rejected,
    /// The name, or a folder above it below the mount root, matches a local-only pattern and
    /// no rejected pattern: the entry is kept on this mount only.
    LocalOnly,
    /// `.mindmount` directly under the mount root.
    Reserved,
    TooLong,
}

/// Decides whether a new entry named `name` may be created in folder `parent` (spec:
/// patterns apply only to creation; existing server entries with such names stay usable).
/// A name matching both lists is rejected. Runs before `FsPath::join`, which would reject a
/// long name as an invalid path.
pub fn check_new_name(
    rejected: &NamePatterns,
    local_only: &NamePatterns,
    root: &FsPath,
    parent: &FsPath,
    name: &str,
) -> NameCheck {
    if name.len() > MAX_NAME_BYTES {
        return NameCheck::TooLong;
    }
    if parent == root && name == STATUS_DIR_NAME {
        return NameCheck::Reserved;
    }
    let parent_segments = || segments_below_root(root, parent);
    if rejected.matches(name) || parent_segments().any(|segment| rejected.matches(segment)) {
        return NameCheck::Rejected;
    }
    if local_only.matches(name) || parent_segments().any(|segment| local_only.matches(segment)) {
        return NameCheck::LocalOnly;
    }
    NameCheck::Allowed
}

/// The names of `path` below `root`, outermost first: none for the root itself or a path
/// outside it.
pub fn segments_below_root<'a>(
    root: &FsPath,
    path: &'a FsPath,
) -> impl Iterator<Item = &'a str> + use<'a> {
    let below_root = if path.is_same_or_descendant_of(root) && path != root {
        &path.as_str()[root.child_prefix().len()..]
    } else {
        ""
    };
    below_root.split('/').filter(|segment| !segment.is_empty())
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    fn check(root: &str, parent: &str, name: &str) -> NameCheck {
        check_new_name(
            &NamePatterns::default_rejected(),
            &NamePatterns::default(),
            &p(root),
            &p(parent),
            name,
        )
    }

    #[test]
    fn rejects_cache_folders_and_anything_below_them() {
        assert_eq!(check("/", "/tools", "__pycache__"), NameCheck::Rejected);
        assert_eq!(
            check("/", "/tools/__pycache__/x", "index.pyc"),
            NameCheck::Rejected
        );
    }

    #[test]
    fn dependency_folders_are_allowed_by_default() {
        for name in ["node_modules", ".venv", "venv", "target", ".git"] {
            assert_eq!(check("/", "/a", name), NameCheck::Allowed, "{name}");
        }
        for name in ["__pycache__", "x.swp"] {
            assert_eq!(check("/", "/a", name), NameCheck::Rejected, "{name}");
        }
    }

    #[test]
    fn rejects_editor_scratch_files() {
        for name in [".x.md.swp", "x.md~", ".#x.md", "4913", ".x.swo"] {
            assert_eq!(check("/", "/a", name), NameCheck::Rejected, "{name}");
        }
    }

    #[test]
    fn allows_ordinary_names_and_temp_files() {
        for name in ["report.md", ".report.md.tmp", "tmpk2j3h4", "targets.csv"] {
            assert_eq!(check("/", "/a", name), NameCheck::Allowed, "{name}");
        }
    }

    #[test]
    fn only_names_below_the_root_count() {
        assert_eq!(
            check("/proj/target", "/proj/target", "out.txt"),
            NameCheck::Allowed
        );
        assert_eq!(
            check("/proj/target", "/proj/target/sub", "out.txt"),
            NameCheck::Allowed
        );
    }

    #[test]
    fn reserves_the_status_folder_at_the_root_only() {
        assert_eq!(check("/r", "/r", ".mindmount"), NameCheck::Reserved);
        assert_eq!(check("/r", "/r/a", ".mindmount"), NameCheck::Allowed);
    }

    #[test]
    fn rejects_names_longer_than_name_max() {
        assert_eq!(check("/", "/a", &"x".repeat(256)), NameCheck::TooLong);
        assert_eq!(check("/", "/a", &"x".repeat(255)), NameCheck::Allowed);
    }

    fn check_local_only(parent: &str, name: &str, rejected: &[&str], local: &[&str]) -> NameCheck {
        check_new_name(
            &NamePatterns::new(rejected).unwrap(),
            &NamePatterns::new(local).unwrap(),
            &p("/"),
            &p(parent),
            name,
        )
    }

    #[test]
    fn local_only_names_match_below_a_matching_folder() {
        let local = DEFAULT_LOCAL_ONLY_NAMES_NFS;
        assert_eq!(
            check_local_only("/.Trashes/a/b", "x", &[], local),
            NameCheck::LocalOnly
        );
        assert_eq!(
            check_local_only("/a", "._x", &[], local),
            NameCheck::LocalOnly
        );
        assert_eq!(check_local_only("/a", "x", &[], local), NameCheck::Allowed);
    }

    #[test]
    fn rejected_wins_over_local_only() {
        assert_eq!(
            check_local_only("/a", "x.swp", &["*.swp"], &["*.swp"]),
            NameCheck::Rejected
        );
    }

    #[test]
    fn status_folder_stays_reserved_with_local_only_names() {
        assert_eq!(
            check_local_only("/", ".mindmount", &[], &[".mindmount"]),
            NameCheck::Reserved
        );
    }
}
