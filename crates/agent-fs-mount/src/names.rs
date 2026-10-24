use agent_fs_proto::path::FsPath;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Dependency/build folders and editor scratch files. Matched against each name of a new
/// path below the mount root (spec "Rejected names").
pub const DEFAULT_REJECTED_NAMES: &[&str] = &[
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".git",
    "target",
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

/// The name reserved for the status folder at the mount root.
pub const STATUS_DIR_NAME: &str = ".agent-fs";
/// Linux `NAME_MAX`.
pub const MAX_NAME_BYTES: usize = 255;

#[derive(Debug, Clone)]
pub struct RejectedNames {
    patterns: Vec<String>,
    set: GlobSet,
}

impl RejectedNames {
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

impl Default for RejectedNames {
    fn default() -> Self {
        Self::new(DEFAULT_REJECTED_NAMES).expect("default patterns are valid globs")
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum NameCheck {
    Allowed,
    /// The name, or a folder above it below the mount root, matches a rejected pattern.
    Rejected,
    /// `.agent-fs` directly under the mount root.
    Reserved,
    TooLong,
}

/// Decides whether a new entry named `name` may be created in folder `parent` (spec:
/// patterns apply only to creation; existing server entries with such names stay usable).
/// Runs before `FsPath::join`, which would reject a long name as an invalid path.
pub fn check_new_name(
    rejected: &RejectedNames,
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

/// `FsPath::join` errors as error numbers: a too-long path is `ENAMETOOLONG`, anything
/// else (`.`/`..`, NUL, empty) is `EINVAL`.
pub fn join_errno(error: agent_fs_proto::path::PathError) -> crate::errno::Errno {
    use agent_fs_proto::path::PathError;
    match error {
        PathError::TooLong | PathError::SegmentTooLong => crate::errno::Errno::ENAMETOOLONG,
        _ => crate::errno::Errno::EINVAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn check(root: &str, parent: &str, name: &str) -> NameCheck {
        check_new_name(&RejectedNames::default(), &p(root), &p(parent), name)
    }

    #[test]
    fn rejects_dependency_folders_and_anything_below_them() {
        assert_eq!(check("/", "/tools", "node_modules"), NameCheck::Rejected);
        assert_eq!(
            check("/", "/tools/node_modules/x", "index.js"),
            NameCheck::Rejected
        );
        assert_eq!(check("/", "/a", "__pycache__"), NameCheck::Rejected);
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
        assert_eq!(check("/r", "/r", ".agent-fs"), NameCheck::Reserved);
        assert_eq!(check("/r", "/r/a", ".agent-fs"), NameCheck::Allowed);
    }

    #[test]
    fn rejects_names_longer_than_name_max() {
        assert_eq!(check("/", "/a", &"x".repeat(256)), NameCheck::TooLong);
        assert_eq!(check("/", "/a", &"x".repeat(255)), NameCheck::Allowed);
    }

    #[test]
    fn long_and_invalid_joins_map_to_errnos() {
        let error = FsPath::root().join(&"x".repeat(256)).unwrap_err();
        assert_eq!(join_errno(error), crate::errno::Errno::ENAMETOOLONG);
        let error = FsPath::root().join("..").unwrap_err();
        assert_eq!(join_errno(error), crate::errno::Errno::EINVAL);
    }
}
