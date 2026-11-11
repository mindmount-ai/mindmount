use mindmount_proto::ids::{NodeId, Version};

use crate::error::{AppError, AppResult};

/// How errors name the node a precondition guards.
const FILE: &str = "file";
const DESTINATION: &str = "destination";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Precondition {
    #[default]
    None,
    IfMatch {
        node_id: NodeId,
        version: Version,
    },
    CreateOnly,
    /// The target must exist at exactly this version.
    IfVersion(Version),
}

impl Precondition {
    /// Whether the write depends on the target's current state.
    pub fn is_conditional(self) -> bool {
        self != Self::None
    }

    /// `IfVersion` when the request names a version; no condition otherwise.
    pub fn if_version(version: Option<Version>) -> Self {
        version.map_or(Self::None, Self::IfVersion)
    }

    /// Checks the file at a path against `existing`: its id and locked version, or `None`
    /// when the path is free.
    pub fn check(self, existing: Option<(NodeId, Version)>) -> AppResult<()> {
        self.check_named(FILE, existing)
    }

    /// `check` for the file a move would replace.
    pub fn check_destination(self, existing: Option<(NodeId, Version)>) -> AppResult<()> {
        self.check_named(DESTINATION, existing)
    }

    fn check_named(self, subject: &str, existing: Option<(NodeId, Version)>) -> AppResult<()> {
        let changed = || {
            Err(AppError::version_conflict(format!(
                "{subject} changed since it was read"
            )))
        };
        match (self, existing) {
            (Self::None, _) | (Self::CreateOnly, None) => Ok(()),
            (Self::CreateOnly, Some(_)) => Err(AppError::version_conflict(format!(
                "{subject} already exists"
            ))),
            (Self::IfMatch { .. } | Self::IfVersion(_), None) => Err(AppError::version_conflict(
                format!("{subject} does not exist"),
            )),
            (Self::IfMatch { node_id, version }, Some((id, current))) => {
                if node_id == id && version == current {
                    Ok(())
                } else {
                    changed()
                }
            }
            (Self::IfVersion(expected), Some((_, current))) => {
                if expected == current {
                    Ok(())
                } else {
                    changed()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mindmount_proto::error::ErrorCode;

    use super::*;

    const VERSION: Version = Version::new(3);
    const NEXT_VERSION: Version = Version::new(4);

    fn assert_conflict(result: AppResult<()>, message: &str) {
        let error = result.expect_err("the precondition should fail");
        assert_eq!(error.code, ErrorCode::VersionConflict);
        assert_eq!(error.message, message);
    }

    fn if_match(node_id: NodeId) -> Precondition {
        Precondition::IfMatch {
            node_id,
            version: VERSION,
        }
    }

    #[test]
    fn unconditional_accepts_anything() {
        let id = NodeId::new_v4();
        assert!(Precondition::None.check(None).is_ok());
        assert!(Precondition::None.check(Some((id, VERSION))).is_ok());
        assert!(Precondition::None.check_destination(None).is_ok());
    }

    #[test]
    fn create_only_needs_a_free_path() {
        assert!(Precondition::CreateOnly.check(None).is_ok());
        assert_conflict(
            Precondition::CreateOnly.check(Some((NodeId::new_v4(), VERSION))),
            "file already exists",
        );
    }

    #[test]
    fn if_match_needs_the_same_node_at_the_same_version() {
        let id = NodeId::new_v4();
        assert!(if_match(id).check(Some((id, VERSION))).is_ok());
        assert_conflict(if_match(id).check(None), "file does not exist");
        assert_conflict(
            if_match(id).check(Some((id, NEXT_VERSION))),
            "file changed since it was read",
        );
        assert_conflict(
            if_match(id).check(Some((NodeId::new_v4(), VERSION))),
            "file changed since it was read",
        );
    }

    #[test]
    fn if_version_needs_the_same_version() {
        let id = NodeId::new_v4();
        let precondition = Precondition::IfVersion(VERSION);
        assert!(precondition.check(Some((id, VERSION))).is_ok());
        assert_conflict(precondition.check(None), "file does not exist");
        assert_conflict(
            precondition.check(Some((id, NEXT_VERSION))),
            "file changed since it was read",
        );
    }

    #[test]
    fn if_version_is_a_condition_only_when_a_version_is_named() {
        assert_eq!(Precondition::if_version(None), Precondition::None);
        assert_eq!(
            Precondition::if_version(Some(VERSION)),
            Precondition::IfVersion(VERSION)
        );
    }

    #[test]
    fn a_destination_is_named_as_one() {
        let id = NodeId::new_v4();
        assert!(if_match(id).check_destination(Some((id, VERSION))).is_ok());
        assert_conflict(
            if_match(id).check_destination(None),
            "destination does not exist",
        );
        assert_conflict(
            if_match(id).check_destination(Some((id, NEXT_VERSION))),
            "destination changed since it was read",
        );
    }
}
