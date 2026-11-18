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
    /// The content does not have the expected content hash the request carried.
    ContentMismatch,
    /// A delta holds more COPY commands than `delta::MAX_DELTA_COPIES`; a full upload of the
    /// same content is accepted.
    DeltaTooComplex,
    Unavailable,
    Internal,
}

crate::names::wire_names!(ErrorCode, "error code", {
    InvalidPath => "invalid_path", InvalidRequest => "invalid_request",
    Unauthenticated => "unauthenticated", Forbidden => "forbidden", NotFound => "not_found",
    AlreadyExists => "already_exists", NotADirectory => "not_a_directory",
    IsADirectory => "is_a_directory", LinkLoop => "link_loop",
    ExternalKeyConflict => "external_key_conflict", VersionConflict => "version_conflict",
    TooLarge => "too_large", ContentMismatch => "content_mismatch",
    DeltaTooComplex => "delta_too_complex",
    Unavailable => "unavailable", Internal => "internal",
});

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    const ALL_CODES: [ErrorCode; 16] = [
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
