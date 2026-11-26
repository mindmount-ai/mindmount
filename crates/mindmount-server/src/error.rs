use std::error::Error;
use std::fmt;
use std::sync::Arc;

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use mindmount_proto::error::{ApiError, ErrorCode};
use mindmount_proto::ids::CarrierId;
use mindmount_proto::path::{FsPath, PathError};
use mindmount_proto::wire::NOT_STARTED_HEADER;

tokio::task_local! {
    /// Set per request by the request-id middleware; read when rendering errors.
    pub static REQUEST_ID: String;
}

pub type AppResult<T> = Result<T, AppError>;

/// A database that is down or busy usually recovers within this; clients wait this long.
const UNAVAILABLE_RETRY_AFTER_SECS: u64 = 1;
/// Shown instead of an internal error's message, which can name internals.
const INTERNAL_ERROR_MESSAGE: &str = "internal error";

#[derive(Debug, Clone)]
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
    /// What went wrong underneath. Logged with the error, never sent: `public_message` and
    /// the response body do not read it. An `Arc` keeps `AppError` `Clone`, which the
    /// concealment middleware relies on.
    source: Option<Arc<dyn Error + Send + Sync>>,
    /// The database cancelled a statement at the search time budget. Search and tree walks
    /// answer a partial result for this and for nothing else.
    statement_timeout: bool,
    /// The handler never started, so the request changed nothing (`not_started`).
    not_started: bool,
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl Error for AppError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn Error + 'static))
    }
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
    pub link_carriers: Vec<CarrierId>,
    /// The physical path the request reached through those links.
    pub physical: FsPath,
    /// Carrier of the node that caused the error.
    pub node_carrier: CarrierId,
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
            source: None,
            statement_timeout: false,
            not_started: false,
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
    /// The tenant settings are no longer the ones the client read.
    pub fn settings_changed_since_read() -> Self {
        Self::version_conflict("settings changed since they were read")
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
    /// The written content does not have the content hash the request expected.
    pub fn content_mismatch() -> Self {
        Self::new(
            ErrorCode::ContentMismatch,
            "the content does not have the expected content hash",
        )
    }
    /// A delta holds more COPY commands than the server allows.
    pub fn delta_too_complex(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DeltaTooComplex, message)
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

    /// An internal error whose `context` names the operation that failed (`"loading a
    /// node"`) and whose cause stays in the logs. The client still gets `internal error`.
    pub fn internal_from(
        context: &'static str,
        source: impl Error + Send + Sync + 'static,
    ) -> Self {
        Self::internal(context).with_source(source)
    }

    /// Marks the answer with `x-mindmount-not-started: true`. Set only where the handler has
    /// not started: the client sends such a request again, even a write without a key.
    pub fn not_started(mut self) -> Self {
        self.not_started = true;
        self
    }

    pub fn with_source(mut self, source: impl Error + Send + Sync + 'static) -> Self {
        self.source = Some(Arc::new(source));
        self
    }

    /// `code: message: cause: cause`, for logs.
    pub fn report(&self) -> String {
        let mut report = self.to_string();
        append_causes(&mut report, self.source());
        report
    }

    pub fn is_statement_timeout(&self) -> bool {
        self.statement_timeout
    }

    /// The database ended the transaction in a deadlock or a serialization failure: the whole
    /// transaction, run again from its start, can succeed.
    pub fn is_transaction_conflict(&self) -> bool {
        std::iter::successors(self.source(), |&error| error.source())
            .filter_map(|error| error.downcast_ref::<sqlx::Error>())
            .any(|error| {
                sqlstate(error)
                    .is_some_and(|code| TRANSACTION_CONFLICT_SQLSTATES.contains(&code.as_str()))
            })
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
            ErrorCode::ContentMismatch | ErrorCode::DeltaTooComplex => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl AppError {
    /// The API's error body for this error, with the request's id.
    fn api_error(&self) -> ApiError {
        ApiError {
            code: self.code,
            message: self.public_message(),
            path: self.path.clone(),
            request_id: REQUEST_ID.try_with(Clone::clone).unwrap_or_default(),
            item_index: self.item_index,
        }
    }

    /// The error body of one batch item, which is rendered inside a `200` rather than as a
    /// response; a system failure is logged here, as `into_response` logs it. The caller
    /// settles concealment first: an obstruction is not carried.
    pub fn into_item_error(self) -> ApiError {
        self.log_system_failure();
        self.api_error()
    }

    /// A system failure is logged here, once, with its cause chain; conversions into
    /// `AppError` never log, so a failure is not logged twice or, when it ends in a 503, not
    /// at all. An internal error is a bug (`error`); a 503 is expected under load (`warn`).
    fn log_system_failure(&self) {
        if self.code == ErrorCode::Internal {
            tracing::error!(error = %self.report(), "request failed");
        } else if self.is_system_failure() {
            tracing::warn!(error = %self.report(), "request failed");
        }
    }
}

/// The challenge of every 401 (RFC 9110 §15.5.2): the one scheme the API accepts.
const WWW_AUTHENTICATE_CHALLENGE: &str = "Bearer";

/// Renders the error as the API's JSON body. The only place a request error is logged
/// (`log_system_failure`).
impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        self.log_system_failure();
        let status = self.status();
        let retry_after = self.retry_after_secs;
        let body = self.api_error();
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if self.not_started {
            response
                .headers_mut()
                .insert(NOT_STARTED_HEADER, HeaderValue::from_static("true"));
        }
        if self.code == ErrorCode::Unauthenticated {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(WWW_AUTHENTICATE_CHALLENGE),
            );
        }
        if let Some(mut obstruction) = self.obstruction {
            obstruction.item_index = self.item_index;
            response.extensions_mut().insert(*obstruction);
        }
        response
    }
}

/// `error` and every cause below it, joined with `: `.
pub fn error_chain(error: &(dyn Error + 'static)) -> String {
    let mut chain = error.to_string();
    append_causes(&mut chain, error.source());
    chain
}

fn append_causes(text: &mut String, mut cause: Option<&(dyn Error + 'static)>) {
    use std::fmt::Write;
    while let Some(error) = cause {
        let _ = write!(text, ": {error}");
        cause = error.source();
    }
}

/// What the log says when a query has no more specific name: `.db(operation)` gives one.
const DEFAULT_DB_OPERATION: &str = "database";
/// SQLSTATE of a statement cancelled by `statement_timeout`.
const STATEMENT_TIMEOUT_SQLSTATE: &str = "57014";

/// Deadlock and serialization failure: the database rolled the transaction back, and the same
/// transaction can succeed when run again.
const TRANSACTION_CONFLICT_SQLSTATES: [&str; 2] = ["40P01", "40001"];

/// Deadlock, serialization failure, lock not available, query cancelled: the same request
/// can succeed when retried.
const RETRYABLE_SQLSTATES: [&str; 4] = [
    TRANSACTION_CONFLICT_SQLSTATES[0],
    TRANSACTION_CONFLICT_SQLSTATES[1],
    "55P03",
    STATEMENT_TIMEOUT_SQLSTATE,
];

/// SQLSTATEs of a connection that is gone: terminated by an administrator, crashed, not yet
/// accepting connections, or a connection exception (08000 general, 08003 does not exist,
/// 08006 failure). Not all of class 08: 08P01 is a protocol violation, which a retry repeats.
const CONNECTION_LOST_SQLSTATES: [&str; 6] = ["57P01", "57P02", "57P03", "08000", "08003", "08006"];

fn sqlstate(error: &sqlx::Error) -> Option<String> {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .map(|code| code.into_owned())
}

fn is_retryable(error: &sqlx::Error) -> bool {
    sqlstate(error).is_some_and(|code| RETRYABLE_SQLSTATES.contains(&code.as_str()))
}

/// The connection to the database broke: a socket error, or the server ended the session.
/// Only `Db` uses it, to decide the one retry of a tenant transaction's opening statement.
pub(crate) fn is_connection_lost(error: &sqlx::Error) -> bool {
    if matches!(error, sqlx::Error::Io(_)) {
        return true;
    }
    sqlstate(error).is_some_and(|code| CONNECTION_LOST_SQLSTATES.contains(&code.as_str()))
}

/// The statement ran past `statement_timeout`: the search time budget ran out.
pub(crate) fn is_statement_timeout(error: &sqlx::Error) -> bool {
    sqlstate(error).is_some_and(|code| code == STATEMENT_TIMEOUT_SQLSTATE)
}

/// A database error with the operation that ran: the cause of an error whose message is
/// a fixed public text.
#[derive(Debug)]
struct DbFailure {
    operation: &'static str,
    source: sqlx::Error,
}

impl fmt::Display for DbFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.operation)
    }
}

impl Error for DbFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

impl AppError {
    pub(crate) fn from_db(operation: &'static str, error: sqlx::Error) -> Self {
        let message = match &error {
            sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::PoolClosed => {
                "database unavailable"
            }
            _ if is_retryable(&error) => "database busy; retry",
            _ => return Self::internal_from(operation, error),
        };
        Self {
            statement_timeout: is_statement_timeout(&error),
            ..Self::unavailable(message)
        }
        .with_source(DbFailure {
            operation,
            source: error,
        })
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        Self::from_db(DEFAULT_DB_OPERATION, error)
    }
}

/// Names the database operation that failed, so the log says which query it was.
pub trait DbContext<T> {
    fn db(self, operation: &'static str) -> AppResult<T>;
}

impl<T> DbContext<T> for Result<T, sqlx::Error> {
    fn db(self, operation: &'static str) -> AppResult<T> {
        self.map_err(|error| AppError::from_db(operation, error))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use crate::log_capture::capture_logs;

    #[test]
    fn a_socket_error_is_a_lost_connection_and_other_errors_are_not() {
        let socket = sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(is_connection_lost(&socket));
        assert!(!is_connection_lost(&sqlx::Error::RowNotFound));
        assert!(!is_connection_lost(&sqlx::Error::PoolTimedOut));
    }

    /// A database error that carries only a SQLSTATE, as Postgres raises one.
    #[derive(Debug)]
    struct Sqlstate(&'static str);

    impl fmt::Display for Sqlstate {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "raised by test ({})", self.0)
        }
    }

    impl Error for Sqlstate {}

    impl sqlx::error::DatabaseError for Sqlstate {
        fn message(&self) -> &str {
            "raised by test"
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    fn raised(sqlstate: &'static str) -> AppError {
        AppError::from(sqlx::Error::Database(Box::new(Sqlstate(sqlstate))))
    }

    #[test]
    fn retryable_database_errors_are_unavailable_with_retry_after() {
        for sqlstate in RETRYABLE_SQLSTATES {
            let error = raised(sqlstate);
            assert_eq!(error.code, ErrorCode::Unavailable, "{sqlstate}");
            assert!(error.retry_after_secs.is_some(), "{sqlstate}");
            assert!(!error.message.contains("raised by test"), "{sqlstate}");
        }
    }

    #[test]
    fn only_a_cancelled_statement_is_marked_as_a_timeout() {
        for sqlstate in RETRYABLE_SQLSTATES {
            assert_eq!(
                raised(sqlstate).is_statement_timeout(),
                sqlstate == STATEMENT_TIMEOUT_SQLSTATE,
                "{sqlstate}"
            );
        }
        assert!(!AppError::from(sqlx::Error::PoolTimedOut).is_statement_timeout());
    }

    /// Only a deadlock and a serialization failure end a transaction that, run again from its
    /// start, can succeed; the locked writes run again on these two alone.
    #[test]
    fn only_a_deadlock_or_a_serialization_failure_is_a_transaction_conflict() {
        for sqlstate in RETRYABLE_SQLSTATES {
            assert_eq!(
                raised(sqlstate).is_transaction_conflict(),
                TRANSACTION_CONFLICT_SQLSTATES.contains(&sqlstate),
                "{sqlstate}"
            );
        }
        assert!(!AppError::from(sqlx::Error::PoolTimedOut).is_transaction_conflict());
    }

    #[test]
    fn unauthenticated_answers_carry_www_authenticate() {
        let response = AppError::unauthenticated("missing bearer token").into_response();
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let response = AppError::invalid_request("x").into_response();
        assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
    }

    #[derive(Debug, thiserror::Error)]
    #[error("disk exploded")]
    struct DiskError;

    fn path(raw: &str) -> FsPath {
        FsPath::parse(raw).unwrap()
    }

    fn obstruction_at(node_path: &str) -> Obstruction {
        Obstruction {
            requested: path("/a/b/c"),
            link_carriers: vec![CarrierId::new_v4()],
            physical: path("/a/b/c"),
            node_carrier: CarrierId::new_v4(),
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

    #[test]
    fn display_names_the_code_the_way_the_wire_does() {
        assert_eq!(
            AppError::unavailable("busy").to_string(),
            "unavailable: busy"
        );
        assert_eq!(
            AppError::not_found("/x").to_string(),
            "not_found: not found"
        );
    }

    #[test]
    fn a_clone_keeps_the_cause() {
        let error = AppError::internal_from("loading a node", DiskError).clone();
        assert_eq!(error.source().unwrap().to_string(), "disk exploded");
        assert_eq!(error.report(), "internal: loading a node: disk exploded");
    }

    #[tokio::test]
    async fn the_log_names_the_cause_and_the_response_does_not() {
        let (response, log) =
            capture_logs(|| AppError::internal_from("loading a node", DiskError).into_response());
        assert!(log.contains("loading a node"), "{log}");
        assert!(log.contains("disk exploded"), "{log}");

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["message"], "internal error");
        assert!(!body.to_string().contains("disk exploded"), "{body}");
    }

    #[test]
    fn a_database_error_keeps_its_cause_and_names_the_operation() {
        let error = Err::<(), _>(sqlx::Error::RowNotFound)
            .db("fetch_node")
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Internal);
        let report = error.report();
        assert!(report.contains("fetch_node"), "{report}");
        assert!(report.contains("no rows returned"), "{report}");

        let plain = AppError::from(sqlx::Error::RowNotFound);
        assert!(plain.report().contains("database"), "{}", plain.report());
    }

    #[test]
    fn an_unavailable_database_keeps_its_cause_and_its_public_message() {
        let error = AppError::from(sqlx::Error::PoolTimedOut);
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.message, "database unavailable");
        assert!(error.source().is_some());
        assert!(!error.is_statement_timeout());
    }

    #[test]
    fn a_system_failure_is_logged_once_with_its_cause_and_the_conversion_logs_nothing() {
        let (error, converted) = capture_logs(|| AppError::from(sqlx::Error::PoolTimedOut));
        assert!(converted.is_empty(), "{converted}");

        let (_response, rendered) = capture_logs(|| error.into_response());
        assert_eq!(rendered.matches("request failed").count(), 1, "{rendered}");
        assert!(rendered.contains("WARN"), "{rendered}");
        assert!(rendered.contains("database"), "{rendered}");
    }

    #[test]
    fn an_internal_error_is_logged_at_error_level_and_a_client_error_is_not_logged() {
        let (_response, internal) = capture_logs(|| AppError::internal("x").into_response());
        assert!(internal.contains("ERROR"), "{internal}");

        let (_response, client) = capture_logs(|| AppError::not_found("/x").into_response());
        assert!(client.is_empty(), "{client}");
    }
}
