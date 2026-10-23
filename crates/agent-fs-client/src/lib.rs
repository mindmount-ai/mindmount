//! HTTP client for agent-fs. Paths are percent-encoded once, per segment, from the
//! unencoded `FsPath`; errors are the server's JSON `ApiError` body.

use agent_fs_proto::api::{
    ChangesResponse, EditRequest, GlobRequest, GlobResponse, GrepLine, GrepRequest, MoveRequest,
    MoveResponse, WriteBatchItem, WriteBatchRequest, WriteBatchResponse,
};
use agent_fs_proto::error::{ApiError, ErrorCode};
use agent_fs_proto::path::FsPath;
use agent_fs_proto::types::{EntryMeta, ListResponse};
use bytes::Bytes;
use reqwest::{Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;

/// Re-exported so callers can build streaming request bodies without their own reqwest dependency.
pub use reqwest;

const TENANT_HEADER: &str = "x-agent-fs-tenant";
const PRINCIPAL_HEADER: &str = "x-agent-fs-principal";
const GROUPS_HEADER: &str = "x-agent-fs-groups";
const SCOPE_HEADER: &str = "x-agent-fs-scope";

#[derive(Clone)]
pub enum Auth {
    Bearer(String),
    /// Open mode (`AGENT_FS_AUTH_MODE=none`). Without a principal the server treats the caller as root.
    Open {
        tenant: String,
        principal: Option<String>,
        groups: Vec<String>,
        scope: Option<String>,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::Open {
                tenant,
                principal,
                groups,
                scope,
            } => f
                .debug_struct("Open")
                .field("tenant", tenant)
                .field("principal", principal)
                .field("groups", groups)
                .field("scope", scope)
                .finish(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("agent-fs returned {status}: {}", error.as_ref().map_or("(no error body)", |e| e.message.as_str()))]
    Api {
        status: u16,
        error: Option<ApiError>,
    },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    /// A line of a streamed (NDJSON) response that is not the expected JSON.
    #[error("malformed NDJSON line: {0}")]
    Decode(#[source] serde_json::Error),
}

impl ClientError {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Api {
                error: Some(error), ..
            } => Some(error.code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ClientError>;

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    auth: Auth,
}

impl Client {
    pub fn new(base_url: impl Into<String>, auth: Auth) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            auth,
        }
    }

    fn request(&self, method: Method, path_and_query: &str) -> RequestBuilder {
        let builder = self
            .http
            .request(method, format!("{}{}", self.base_url, path_and_query));
        match &self.auth {
            Auth::Bearer(token) => builder.bearer_auth(token),
            Auth::Open {
                tenant,
                principal,
                groups,
                scope,
            } => {
                let mut builder = builder.header(TENANT_HEADER, tenant);
                if let Some(principal) = principal {
                    builder = builder.header(PRINCIPAL_HEADER, principal);
                }
                if !groups.is_empty() {
                    builder = builder.header(GROUPS_HEADER, groups.join(","));
                }
                if let Some(scope) = scope {
                    builder = builder.header(SCOPE_HEADER, scope);
                }
                builder
            }
        }
    }

    fn file_url(path: &FsPath) -> String {
        format!("/v1/files/{}", path.to_url_tail())
    }

    async fn checked(response: Response) -> Result<Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        Err(ClientError::Api {
            status,
            error: response.json().await.ok(),
        })
    }

    async fn json<T: DeserializeOwned>(builder: RequestBuilder) -> Result<T> {
        Ok(Self::checked(builder.send().await?).await?.json().await?)
    }

    async fn ndjson<T: DeserializeOwned>(builder: RequestBuilder) -> Result<Vec<T>> {
        let text = Self::checked(builder.send().await?).await?.text().await?;
        parse_ndjson(&text)
    }

    /// Uploads `body`; pass `Body::wrap_stream` to upload without buffering the file.
    pub async fn put(
        &self,
        path: &FsPath,
        body: impl Into<reqwest::Body>,
        content_type: Option<&str>,
    ) -> Result<EntryMeta> {
        let mut builder = self.request(Method::PUT, &Self::file_url(path)).body(body);
        if let Some(content_type) = content_type {
            builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        Self::json(builder).await
    }

    /// Reads the whole file into memory; use `read_response` for large files.
    pub async fn read(&self, path: &FsPath) -> Result<Bytes> {
        Ok(self.read_response(path).await?.bytes().await?)
    }

    /// The checked response, for streaming a file with `bytes_stream()`.
    pub async fn read_response(&self, path: &FsPath) -> Result<Response> {
        Self::checked(
            self.request(Method::GET, &Self::file_url(path))
                .send()
                .await?,
        )
        .await
    }

    pub async fn stat(&self, path: &FsPath) -> Result<EntryMeta> {
        Self::json(
            self.request(Method::GET, "/v1/stat")
                .query(&[("path", path.as_str())]),
        )
        .await
    }

    pub async fn list(
        &self,
        path: &FsPath,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ListResponse> {
        let mut query = vec![("path", path.as_str().to_owned())];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor.to_owned()));
        }
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        Self::json(self.request(Method::GET, "/v1/list").query(&query)).await
    }

    /// Every entry of a folder, following `next_cursor` page by page.
    pub async fn list_all(&self, path: &FsPath) -> Result<Vec<EntryMeta>> {
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self.list(path, cursor.as_deref(), None).await?;
            entries.extend(page.entries);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    pub async fn delete(&self, path: &FsPath) -> Result<()> {
        Self::checked(
            self.request(Method::DELETE, &Self::file_url(path))
                .send()
                .await?,
        )
        .await?;
        Ok(())
    }

    pub async fn move_path(
        &self,
        from: &FsPath,
        to: &FsPath,
        overwrite: bool,
    ) -> Result<MoveResponse> {
        let body = MoveRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
        };
        Self::json(self.request(Method::POST, "/v1/move").json(&body)).await
    }

    pub async fn edit(&self, request: &EditRequest) -> Result<EntryMeta> {
        Self::json(self.request(Method::POST, "/v1/edit").json(request)).await
    }

    pub async fn glob(&self, request: &GlobRequest) -> Result<GlobResponse> {
        Self::json(self.request(Method::POST, "/v1/glob").json(request)).await
    }

    pub async fn grep(&self, request: &GrepRequest) -> Result<Vec<GrepLine>> {
        Self::ndjson(self.request(Method::POST, "/v1/grep").json(request)).await
    }

    pub async fn changes(
        &self,
        path: &FsPath,
        recursive: bool,
        limit: Option<usize>,
    ) -> Result<ChangesResponse> {
        let mut query = vec![
            ("path", path.as_str().to_owned()),
            ("recursive", recursive.to_string()),
        ];
        if let Some(limit) = limit {
            query.push(("limit", limit.to_string()));
        }
        Self::json(self.request(Method::GET, "/v1/changes").query(&query)).await
    }

    pub async fn write_batch(&self, items: Vec<WriteBatchItem>) -> Result<WriteBatchResponse> {
        Self::json(
            self.request(Method::POST, "/v1/write-batch")
                .json(&WriteBatchRequest { items }),
        )
        .await
    }
}

/// One value per non-blank line.
fn parse_ndjson<T: DeserializeOwned>(text: &str) -> Result<Vec<T>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(ClientError::Decode))
        .collect()
}

#[cfg(test)]
mod tests {
    use agent_fs_proto::api::GrepLine;

    use super::*;

    #[test]
    fn a_malformed_ndjson_line_is_a_decode_error() {
        let parsed = parse_ndjson::<GrepLine>("{\"kind\":\n");
        assert!(matches!(parsed, Err(ClientError::Decode(_))), "{parsed:?}");
        let error = parsed.unwrap_err();
        assert!(
            error.to_string().contains("malformed NDJSON line"),
            "{error}"
        );
        assert_eq!(error.code(), None);
    }
}
