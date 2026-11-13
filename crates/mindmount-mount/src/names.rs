use globset::{Glob, GlobSet, GlobSetBuilder};
use mindmount_proto::path::FsPath;

/// Cache folders, `.git` and editor scratch files. Matched against each name of a new
/// path below the mount root (spec "Rejected names").
pub const DEFAULT_REJECTED_NAMES: &[&str] = &[
    "__pycache__",
    ".git",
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
#[derive(Debug, Clone)]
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

    pub fn matches(&self, name: &str) -> bool {
        self.set.is_match(name)
    }
}

impl NamePatterns {
    pub fn default_rejected() -> Self {
        Self::new(DEFAULT_REJECTED_NAMES).expect("default patterns are valid globs")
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
    /// `.mindmount` directly under the mount root.
    Reserved,
    TooLong,
}

/// Decides whether a new entry named `name` may be created in folder `parent` (spec:
/// patterns apply only to creation; existing server entries with such names stay usable).
/// Runs before `FsPath::join`, which would reject a long name as an invalid path.
pub fn check_new_name(
    rejected: &NamePatterns,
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
    let parent_below_root = if parent.is_same_or_descendant_of(root) && parent != root {
        &parent.as_str()[root.child_prefix().len()..]
    } else {
        ""
    };
    let rejected_parent = parent_below_root
        .split('/')
        .filter(|segment| !segment.is_empty())
        .any(|segment| rejected.matches(segment));
    if rejected_parent || rejected.matches(name) {
        return NameCheck::Rejected;
    }
    NameCheck::Allowed
}

#[cfg(test)]
mod tests {
    use mindmount_testkit::p;

    use super::*;

    fn check(root: &str, parent: &str, name: &str) -> NameCheck {
        check_new_name(
            &NamePatterns::default_rejected(),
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
        assert_eq!(check("/", "/a", ".git"), NameCheck::Rejected);
    }

    #[test]
    fn dependency_folders_are_allowed_by_default() {
        for name in ["node_modules", ".venv", "venv", "target"] {
            assert_eq!(check("/", "/a", name), NameCheck::Allowed, "{name}");
        }
        for name in [".git", "__pycache__", "x.swp"] {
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
}
