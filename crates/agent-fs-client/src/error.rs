use agent_fs_proto::error::{ApiError, ErrorCode};
use reqwest::StatusCode;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("agent-fs returned {status}: {}", error.as_ref().map_or("(no error body)", |e| e.message.as_str()))]
    Api {
        status: u16,
        error: Option<ApiError>,
    },
    #[error("request timed out")]
    Timeout,
    #[error(transparent)]
    Http(reqwest::Error),
    /// The HTTP client could not be built, for example because the system has no CA certificates.
    #[error("cannot build the HTTP client: {0}")]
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
    #[error("the response has no {0} header")]
    MissingHeader(&'static str),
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
        Self::Api {
            status: status.as_u16(),
            error: serde_json::from_slice(body).ok(),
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

    /// The HTTP status of a server error response.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;
