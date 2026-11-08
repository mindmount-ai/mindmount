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

/// A database that is down or busy usually recovers within this; clients wait this long.
const UNAVAILABLE_RETRY_AFTER_SECS: u64 = 1;
/// Shown instead of an internal error's message, which can name internals.
const INTERNAL_ERROR_MESSAGE: &str = "internal error";

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct AppError {
    pub code: ErrorCode,
    pub message: String,
    pub path: Option<String>,
    pub item_index: Option<usize>,
    pub retry_after_secs: Option<u64>,
    /// The node that caused a structural error (a file where a folder was expected). Never
    /// serialized: the concealment middleware turns the error into `not_found` unless the
    /// caller can read it. Boxed to keep `AppResult` small.
    pub obstruction: Option<Box<Obstruction>>,
}

/// Response extension that carries `AppError::obstruction` to the concealment middleware.
///
/// The middleware decides in the order `check_route` uses, so that a caller gets the answer
/// the route they asked about would give, whatever is stored beyond what they may see: the
/// token's `paths` on `requested`, then every link carrier, then the `paths` on `physical`,
/// and only then the obstructing node itself.
#[derive(Debug, Clone)]
pub struct Obstruction {
    /// The path the caller asked for; the only path a concealed error may show, because the
    /// other paths can be physical locations behind a link the caller cannot see.
    pub requested: FsPath,
    /// Carriers of the links followed on the way, which must all be readable.
    pub link_carriers: Vec<Uuid>,
    /// The physical path the request reached through those links.
    pub physical: FsPath,
    /// Carrier of the node that caused the error.
    pub node_carrier: Uuid,
    /// Physical path of the node that caused the error.
    pub path: FsPath,
    /// The batch item the error names. Set from `AppError::item_index` when the error is
    /// rendered (`into_response`); unset before.
    pub item_index: Option<usize>,
}

impl Obstruction {
    /// `error` in place of the structural error, keeping the batch item index.
    pub fn replaced_by(&self, error: AppError) -> AppError {
        match self.item_index {
            Some(index) => error.with_item_index(index),
            None => error,
        }
    }

    /// The error shown instead when the caller cannot see the obstructing node.
    pub fn concealed(&self) -> AppError {
        self.replaced_by(AppError::not_found(&self.requested))
    }
}

impl AppError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            path: None,
            item_index: None,
            retry_after_secs: None,
            obstruction: None,
        }
    }

    pub fn obstructed_by(mut self, obstruction: Obstruction) -> Self {
        self.obstruction = Some(Box::new(obstruction));
        self
    }

    pub fn at(mut self, path: impl ToString) -> Self {
        self.path = Some(path.to_string());
        self
    }

    pub fn with_item_index(mut self, index: usize) -> Self {
        self.item_index = Some(index);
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
    /// The file is no longer the version the client read.
    pub fn changed_since_read() -> Self {
        Self::version_conflict("file changed since it was read")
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
            retry_after_secs: Some(UNAVAILABLE_RETRY_AFTER_SECS),
            ..Self::new(ErrorCode::Unavailable, message)
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    /// The message the client sees: an internal error's own message stays in the logs.
    fn public_message(&self) -> String {
        if self.code == ErrorCode::Internal {
            INTERNAL_ERROR_MESSAGE.to_owned()
        } else {
            self.message.clone()
        }
    }

    /// The system could not answer (a 5xx), as opposed to an answer about the request.
    pub fn is_system_failure(&self) -> bool {
        self.status().is_server_error()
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
            message: self.public_message(),
            path: self.path,
            request_id,
            item_index: self.item_index,
        };
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if let Some(mut obstruction) = self.obstruction {
            obstruction.item_index = self.item_index;
            response.extensions_mut().insert(*obstruction);
        }
        response
    }
}

/// Deadlock, serialization failure, lock not available, query cancelled: the same request
/// can succeed when retried.
const RETRYABLE_SQLSTATES: [&str; 4] = ["40P01", "40001", "55P03", "57014"];

fn is_retryable(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| RETRYABLE_SQLSTATES.contains(&code.as_ref()))
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        match &error {
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed => {
                Self::unavailable("database unavailable")
            }
            _ if is_retryable(&error) => {
                tracing::warn!(%error, "retryable database error");
                Self::unavailable("database busy; retry")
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

    fn obstruction_at(node_path: &str) -> Obstruction {
        Obstruction {
            requested: path("/a/b/c"),
            link_carriers: vec![Uuid::new_v4()],
            physical: path("/a/b/c"),
            node_carrier: Uuid::new_v4(),
            path: path(node_path),
            item_index: None,
        }
    }

    #[tokio::test]
    async fn obstruction_travels_as_a_response_extension_and_is_not_serialized() {
        let sent = obstruction_at("/a/b");
        let response = AppError::not_a_directory("/a/b/c")
            .obstructed_by(sent.clone())
            .into_response();

        let obstruction = response.extensions().get::<Obstruction>().unwrap();
        assert_eq!(obstruction.link_carriers, sent.link_carriers);
        assert_eq!(obstruction.node_carrier, sent.node_carrier);
        assert_eq!(obstruction.path, path("/a/b"));

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let fields: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(fields, ["code", "message", "path", "request_id"], "{body}");
    }

    #[test]
    fn the_rendered_obstruction_carries_the_item_index_in_either_order() {
        let before = AppError::not_a_directory("/a/b/c")
            .obstructed_by(obstruction_at("/a/b"))
            .with_item_index(3);
        let after = AppError::not_a_directory("/a/b/c")
            .with_item_index(3)
            .obstructed_by(obstruction_at("/a/b"));

        for error in [before, after] {
            let response = error.into_response();
            let obstruction = response.extensions().get::<Obstruction>().unwrap();
            assert_eq!(obstruction.item_index, Some(3));
        }
    }

    #[test]
    fn concealed_obstruction_is_not_found_at_the_requested_path_with_the_item_index() {
        let response = AppError::not_a_directory("/a/b/c")
            .with_item_index(2)
            .obstructed_by(obstruction_at("/a/b"))
            .into_response();

        let concealed = response
            .extensions()
            .get::<Obstruction>()
            .unwrap()
            .concealed();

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
