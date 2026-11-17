use mindmount_proto::error::{ApiError, ErrorCode};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("mindmount returned {status}: {}", server_message(error, unrecognized))]
    Api {
        status: u16,
        error: Option<ApiError>,
        /// The body of an error whose code this client does not know: a newer server's reason.
        /// Boxed to keep `ClientError`, returned by every call, small.
        unrecognized: Option<Box<UnrecognizedError>>,
    },
    #[error("request timed out")]
    Timeout,
    #[error(transparent)]
    Http(reqwest::Error),
    /// The HTTP client could not be built, for example because the system has no CA certificates.
    #[error("cannot build the HTTP client")]
    Build(#[source] reqwest::Error),
    /// A response body, or one line of an NDJSON body, that is not the JSON the call expects:
    /// `what` is the short name of the Rust type it was read as (`EntryMeta`, `Vec<GrepLine>`).
    #[error("cannot decode the response as {what}: {source}")]
    Decode {
        what: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("cannot read the token file: {0}")]
    TokenFile(#[source] std::io::Error),
    #[error("the token file does not hold a valid header value")]
    InvalidToken,
    /// The change feed socket failed: it could not connect, or was lost without a close frame.
    #[error("the change feed connection failed: {0}")]
    Feed(#[source] Box<tokio_tungstenite::tungstenite::Error>),
    /// The server ended the change feed with a close frame; `code` is its close code, absent
    /// when the frame carried none.
    #[error("the change feed was closed by the server (code {})", code.map_or("none".to_owned(), |code| code.to_string()))]
    FeedClosed { code: Option<u16> },
    /// The server sent a frame the feed protocol does not allow, such as a binary one.
    #[error("the change feed sent an unexpected frame")]
    FeedProtocol,
    #[error("the response has no {0} header")]
    MissingHeader(&'static str),
}

fn server_message<'a>(
    error: &'a Option<ApiError>,
    unrecognized: &'a Option<Box<UnrecognizedError>>,
) -> &'a str {
    match (error, unrecognized) {
        (Some(error), _) => &error.message,
        (None, Some(unrecognized)) => &unrecognized.message,
        (None, None) => "(no error body)",
    }
}

/// The code, message and request id of an error body the typed `ApiError` could not read, for
/// example because a newer server sent a code this client does not know. Keeping them lets the
/// caller show the server's reason instead of "(no error body)".
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnrecognizedError {
    pub code: String,
    pub message: String,
    pub request_id: Option<String>,
}

#[derive(Deserialize)]
struct LenientErrorBody {
    code: String,
    message: String,
    request_id: Option<String>,
}

impl From<LenientErrorBody> for UnrecognizedError {
    fn from(body: LenientErrorBody) -> Self {
        Self {
            code: body.code,
            message: body.message,
            request_id: body.request_id,
        }
    }
}

impl From<reqwest::Error> for ClientError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Http(error)
        }
    }
}

impl ClientError {
    /// The error of a non-success response: the server's JSON `ApiError` body, when it has one.
    pub(crate) fn from_response(status: StatusCode, body: &[u8]) -> Self {
        let error: Option<ApiError> = serde_json::from_slice(body).ok();
        let unrecognized = match error {
            Some(_) => None,
            None => serde_json::from_slice::<LenientErrorBody>(body)
                .ok()
                .map(|body| Box::new(UnrecognizedError::from(body))),
        };
        Self::Api {
            status: status.as_u16(),
            error,
            unrecognized,
        }
    }

    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Api {
                error: Some(error), ..
            } => Some(error.code),
            _ => None,
        }
    }

    /// The close code of a feed the server closed.
    pub fn feed_close_code(&self) -> Option<u16> {
        match self {
            Self::FeedClosed { code } => *code,
            _ => None,
        }
    }

    /// The HTTP status of a server error response.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;
