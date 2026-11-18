//! One name API for the wire enums: `as_str`, `Display` and `FromStr` come from one table, so
//! a variant's name is spelled once. serde and `sqlx` still derive their own spelling from
//! `rename_all`; the test below keeps the two in step.

/// A string that names no variant of a wire enum.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind} {value:?}")]
pub struct UnknownName {
    pub kind: &'static str,
    pub value: String,
}

/// `wire_names!(Type, "kind", { Variant => "name", .. })`. The `match` in `as_str` has no
/// wildcard, so a new variant does not compile until it is named.
macro_rules! wire_names {
    ($type:ident, $kind:literal, { $($variant:ident => $name:literal),+ $(,)? }) => {
        impl $type {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),+
                }
            }
        }

        impl ::std::fmt::Display for $type {
            fn fmt(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                formatter.pad(self.as_str())
            }
        }

        impl ::std::str::FromStr for $type {
            type Err = $crate::names::UnknownName;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                match raw {
                    $($name => Ok(Self::$variant),)+
                    _ => Err($crate::names::UnknownName {
                        kind: $kind,
                        value: raw.to_owned(),
                    }),
                }
            }
        }
    };
}
pub(crate) use wire_names;

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use crate::api::{HistorySetting, PrincipalType, TruncatedReason};
    use crate::error::ErrorCode;
    use crate::types::{ChangeOp, NodeKind, VersionKind};

    fn agrees_with_serde<T>(variants: &[T])
    where
        T: Copy
            + PartialEq
            + std::fmt::Debug
            + std::fmt::Display
            + std::str::FromStr
            + Serialize
            + DeserializeOwned,
        T::Err: std::fmt::Debug,
    {
        for &variant in variants {
            let name = serde_json::to_value(variant).unwrap();
            let name = name.as_str().expect("a wire enum serializes to a string");
            assert_eq!(variant.to_string(), name);
            assert_eq!(name.parse::<T>().unwrap(), variant);
        }
    }

    #[test]
    fn every_wire_enum_names_its_variants_as_serde_does() {
        agrees_with_serde(&[NodeKind::File, NodeKind::Link, NodeKind::Dir]);
        agrees_with_serde(&[
            PrincipalType::User,
            PrincipalType::Group,
            PrincipalType::Tenant,
        ]);
        agrees_with_serde(&[
            TruncatedReason::Time,
            TruncatedReason::Bytes,
            TruncatedReason::Scopes,
            TruncatedReason::Limit,
        ]);
        agrees_with_serde(&[
            ErrorCode::InvalidPath,
            ErrorCode::InvalidRequest,
            ErrorCode::Unauthenticated,
            ErrorCode::Forbidden,
            ErrorCode::NotFound,
            ErrorCode::AlreadyExists,
            ErrorCode::NotADirectory,
            ErrorCode::IsADirectory,
            ErrorCode::LinkLoop,
            ErrorCode::ExternalKeyConflict,
            ErrorCode::VersionConflict,
            ErrorCode::TooLarge,
            ErrorCode::ContentMismatch,
            ErrorCode::DeltaTooComplex,
            ErrorCode::Unavailable,
            ErrorCode::Internal,
        ]);
        agrees_with_serde(&[
            ChangeOp::Create,
            ChangeOp::Write,
            ChangeOp::Edit,
            ChangeOp::Move,
            ChangeOp::Delete,
            ChangeOp::Link,
            ChangeOp::Unlink,
            ChangeOp::Acl,
            ChangeOp::Policy,
            ChangeOp::Restore,
            ChangeOp::Metadata,
            ChangeOp::Purge,
        ]);
        agrees_with_serde(&[
            VersionKind::Save,
            VersionKind::Create,
            VersionKind::Restore,
            VersionKind::Move,
            VersionKind::Delete,
            VersionKind::Baseline,
        ]);
        agrees_with_serde(&[HistorySetting::On, HistorySetting::Off]);
    }

    #[test]
    fn an_unknown_name_says_which_kind_and_what_was_given() {
        let error = "robot".parse::<PrincipalType>().unwrap_err();
        assert_eq!(error.to_string(), "unknown principal type \"robot\"");
    }

    #[test]
    fn display_honours_width_so_columns_can_align() {
        assert_eq!(format!("{:<6}|", NodeKind::Dir), "dir   |");
    }
}
