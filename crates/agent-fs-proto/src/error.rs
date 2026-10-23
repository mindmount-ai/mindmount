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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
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
            redacted: None,
        };
        let json = serde_json::to_value(&error).unwrap();
        assert_eq!(json["code"], "not_a_directory");
        assert!(json.get("item_index").is_none());
    }
}
