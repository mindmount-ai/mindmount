use agent_fs_proto::error::{ApiError, ErrorCode};
use agent_fs_proto::path::{FsPath, PathError};
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use uuid::Uuid;

tokio::task_local! {
    /// Set per request by the request-id middleware; read when rendering errors.
    pub static REQUEST_ID: String;
}

pub type AppResult<T> = Result<T, AppError>;

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub path: Option<String>,
    pub item_index: Option<usize>,
    pub redacted: Option<bool>,
    pub retry_after_secs: Option<u64>,
    /// The node that caused a structural error (a file where a folder was expected). Never
    /// serialized (boxed to keep `AppResult` small): the concealment middleware turns the error into `not_found` unless the
    /// caller can read it.
    pub obstruction: Option<Box<Obstruction>>,
}

/// Response extension that carries `AppError::obstruction` to the concealment middleware.
#[derive(Debug, Clone)]
pub struct Obstruction {
    /// Every carrier the caller must be able to read for the structural error to be revealed:
    /// the obstructing node's carrier plus the carrier of each traversed link.
    pub carriers: Vec<Uuid>,
    /// Physical path of the obstructing node; checked against the token's `paths`.
    pub path: FsPath,
    /// The path the caller asked for; the only path a concealed error may show, because
    /// `path` can be a physical location behind a link the caller cannot see.
    pub requested_path: Option<String>,
    pub item_index: Option<usize>,
}

impl Obstruction {
    /// The error shown instead when the caller cannot read the obstructing node.
    pub fn concealed(&self) -> AppError {
        let error = match &self.requested_path {
            Some(requested) => AppError::not_found(requested),
            None => AppError::new(ErrorCode::NotFound, "not found"),
        };
        match self.item_index {
            Some(index) => error.with_item_index(index),
            None => error,
        }
    }
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            path: None,
            item_index: None,
            redacted: None,
            retry_after_secs: None,
            obstruction: None,
        }
    }

    pub fn obstructed_by(mut self, carriers: Vec<Uuid>, path: FsPath) -> Self {
        self.obstruction = Some(Box::new(Obstruction {
            carriers,
            path,
            requested_path: self.path.clone(),
            item_index: self.item_index,
        }));
        self
    }

    fn at(mut self, path: impl ToString) -> Self {
        self.path = Some(path.to_string());
        self
    }

    pub fn with_item_index(mut self, index: usize) -> Self {
        self.item_index = Some(index);
        if let Some(obstruction) = &mut self.obstruction {
            obstruction.item_index = Some(index);
        }
        self
    }

    pub fn not_found(path: impl ToString) -> Self {
        Self::new(ErrorCode::NotFound, "not found").at(path)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, message)
    }
    pub fn invalid_path(error: PathError) -> Self {
        Self::new(ErrorCode::InvalidPath, error.to_string())
    }
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthenticated, message)
    }
    pub fn version_conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::VersionConflict, message)
    }
    pub fn already_exists(path: impl ToString) -> Self {
        Self::new(ErrorCode::AlreadyExists, "already exists").at(path)
    }
    pub fn not_a_directory(path: impl ToString) -> Self {
        Self::new(ErrorCode::NotADirectory, "a path component is a file").at(path)
    }
    pub fn is_a_directory(path: impl ToString) -> Self {
        Self::new(ErrorCode::IsADirectory, "path is a folder").at(path)
    }
    pub fn link_loop(path: impl ToString) -> Self {
        Self::new(ErrorCode::LinkLoop, "too many link hops").at(path)
    }
    pub fn external_key_conflict(key: &str) -> Self {
        Self::new(
            ErrorCode::ExternalKeyConflict,
            format!("external key {key:?} belongs to a node at another path"),
        )
    }
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TooLarge, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self {
            retry_after_secs: Some(1),
            ..Self::new(ErrorCode::Unavailable, message)
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn status(&self) -> StatusCode {
        match self.code {
            ErrorCode::InvalidPath | ErrorCode::InvalidRequest => StatusCode::BAD_REQUEST,
            ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::AlreadyExists
            | ErrorCode::NotADirectory
            | ErrorCode::IsADirectory
            | ErrorCode::LinkLoop
            | ErrorCode::ExternalKeyConflict => StatusCode::CONFLICT,
            ErrorCode::VersionConflict => StatusCode::PRECONDITION_FAILED,
            ErrorCode::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.code == ErrorCode::Internal {
            tracing::error!(message = %self.message, "internal error");
        }
        let request_id = REQUEST_ID.try_with(Clone::clone).unwrap_or_default();
        let status = self.status();
        let retry_after = self.retry_after_secs;
        let body = ApiError {
            code: self.code,
            message: if self.code == ErrorCode::Internal {
                "internal error".into()
            } else {
                self.message
            },
            path: self.path,
            request_id,
            item_index: self.item_index,
            redacted: self.redacted,
        };
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if let Some(obstruction) = self.obstruction {
            response.extensions_mut().insert(*obstruction);
        }
        response
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        match &error {
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed => {
                Self::unavailable("database unavailable")
            }
            _ => Self::internal(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    #[test]
    fn obstruction_travels_as_a_response_extension_and_is_not_serialized() {
        let carriers = vec![Uuid::new_v4(), Uuid::new_v4()];
        let response = AppError::not_a_directory("/a/b/c")
            .obstructed_by(carriers.clone(), path("/a/b"))
            .into_response();

        let obstruction = response.extensions().get::<Obstruction>().unwrap();
        assert_eq!(obstruction.carriers, carriers);
        assert_eq!(obstruction.path, path("/a/b"));
    }

    #[test]
    fn with_item_index_keeps_the_obstruction_in_sync_in_either_order() {
        let before = AppError::not_a_directory("/a/b/c")
            .obstructed_by(vec![Uuid::new_v4()], path("/a/b"))
            .with_item_index(3);
        let after = AppError::not_a_directory("/a/b/c")
            .with_item_index(3)
            .obstructed_by(vec![Uuid::new_v4()], path("/a/b"));

        assert_eq!(before.obstruction.unwrap().item_index, Some(3));
        assert_eq!(after.obstruction.unwrap().item_index, Some(3));
    }

    #[test]
    fn concealed_obstruction_is_not_found_at_the_requested_path_with_the_item_index() {
        let error = AppError::not_a_directory("/a/b/c")
            .with_item_index(2)
            .obstructed_by(vec![Uuid::new_v4()], path("/a/b"));

        let concealed = error.obstruction.unwrap().concealed();

        assert_eq!(concealed.code, ErrorCode::NotFound);
        assert_eq!(concealed.path.as_deref(), Some("/a/b/c"));
        assert_eq!(concealed.item_index, Some(2));
        assert!(concealed.obstruction.is_none());
    }

    #[test]
    fn errors_without_an_obstruction_carry_no_extension() {
        let response = AppError::not_found("/x").into_response();
        assert!(response.extensions().get::<Obstruction>().is_none());
    }
}
