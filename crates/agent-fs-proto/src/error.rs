use serde::{Deserialize, Serialize};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidPath,
    InvalidRequest,
    Unauthenticated,
    Forbidden,
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    LinkLoop,
    ExternalKeyConflict,
    VersionConflict,
    TooLarge,
    Unavailable,
    Internal,
}

impl ErrorCode {
    /// The name on the wire. Matches the serde form; the test below pins it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidPath => "invalid_path",
            Self::InvalidRequest => "invalid_request",
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::NotADirectory => "not_a_directory",
            Self::IsADirectory => "is_a_directory",
            Self::LinkLoop => "link_loop",
            Self::ExternalKeyConflict => "external_key_conflict",
            Self::VersionConflict => "version_conflict",
            Self::TooLarge => "too_large",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_wire_format() {
        let error = ApiError {
            code: ErrorCode::NotADirectory,
            message: "x".into(),
            path: Some("/a".into()),
            request_id: "r1".into(),
            item_index: None,
        };
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["code"], "not_a_directory");
        assert!(json.get("item_index").is_none());
    }

    /// Every variant. A new variant needs a line here and a bump of the length.
    const ALL_CODES: [ErrorCode; 14] = [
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
        ErrorCode::Unavailable,
        ErrorCode::Internal,
    ];

    #[test]
    fn the_name_of_a_code_is_its_wire_string() {
        for code in ALL_CODES {
            let wire = serde_json::to_value(code).unwrap();
            assert_eq!(wire, code.as_str());
            assert_eq!(code.to_string(), code.as_str());
        }
    }
}
