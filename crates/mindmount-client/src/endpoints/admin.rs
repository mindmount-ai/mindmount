use mindmount_proto::api::{
    AclResponse, CreateLinkRequest, HistorySetting, PutAnchorRequest, ReadableIdsResponse,
    SetAclRequest, TenantSettings,
};
use mindmount_proto::error::ErrorCode;
use mindmount_proto::ids::ETag;
use mindmount_proto::path::FsPath;
use mindmount_proto::types::EntryMeta;
use mindmount_proto::wire::{PathQuery, routes};
use reqwest::Method;

use crate::error::{ClientError, Result};
use crate::transport::{Call, Client, Retry, decode_error};

/// Rounds of read, change and conditional write before `update_tenant_settings` gives up:
/// each lost round means another admin changed the settings within one round trip.
pub const SETTINGS_UPDATE_ATTEMPTS: u32 = 3;

fn path_query(path: &FsPath) -> PathQuery {
    PathQuery { path: path.clone() }
}

impl Client {
    /// The ACL that governs `path`: its nearest carrier and that carrier's entries.
    /// Retried on transient failures.
    pub async fn acl(&self, path: &FsPath) -> Result<AclResponse> {
        let builder = self
            .request(Method::GET, routes::ACL)
            .query(&path_query(path));
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// The ACL carriers the caller may read (`all` for an unrestricted admin). Retried on
    /// transient failures.
    pub async fn readable_ids(&self) -> Result<ReadableIdsResponse> {
        let builder = self.request(Method::GET, routes::READABLE_IDS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// The tenant's stored overrides; `None` is the server default. Retried on transient failures.
    pub async fn tenant_settings(&self) -> Result<TenantSettings> {
        let builder = self.request(Method::GET, routes::TENANT_SETTINGS);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Replaces the entries of `request.path`, making it a carrier. Sent once.
    pub async fn set_acl(&self, request: &SetAclRequest) -> Result<AclResponse> {
        let builder = self.request(Method::PUT, routes::ACL).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the path's own entries: it inherits from its parent again. Sent once.
    pub async fn clear_acl(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::ACL, path).await
    }

    /// Makes `path` an anchor with the given history policy (`None` inherits it); `window_days`
    /// only with `On`. Sent once.
    pub async fn put_anchor(
        &self,
        path: &FsPath,
        history: Option<HistorySetting>,
        window_days: Option<u16>,
    ) -> Result<EntryMeta> {
        let request = PutAnchorRequest {
            path: path.clone(),
            history,
            window_days,
        };
        let builder = self.request(Method::PUT, routes::ANCHORS).json(&request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the anchor at `path`. Sent once.
    pub async fn delete_anchor(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::ANCHORS, path).await
    }

    /// Creates a link at `request.path` to `request.target`. Sent once; `AlreadyExists` when the
    /// path is taken.
    pub async fn create_link(&self, request: &CreateLinkRequest) -> Result<EntryMeta> {
        let builder = self.request(Method::POST, routes::LINKS).json(request);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    /// Removes the link at `path`, not its target. Sent once.
    pub async fn delete_link(&self, path: &FsPath) -> Result<()> {
        self.delete_by_path(routes::LINKS, path).await
    }

    /// Reads the settings with their tag, applies `change` and stores the result only if the
    /// settings still have that tag. When another admin changed them in between (`412`), it
    /// reads them again and re-applies `change`, at most `SETTINGS_UPDATE_ATTEMPTS` times, so
    /// neither change is lost. `change` must set absolute values, which re-applying keeps right.
    pub async fn update_tenant_settings(
        &self,
        change: impl Fn(&mut TenantSettings),
    ) -> Result<TenantSettings> {
        let mut attempt = 1;
        loop {
            let (mut settings, etag) = self.tenant_settings_with_tag().await?;
            change(&mut settings);
            let builder = self
                .request(Method::PUT, routes::TENANT_SETTINGS)
                .header(reqwest::header::IF_MATCH, etag.as_str())
                .json(&settings);
            match self.json(builder, Call::metadata(Retry::No)).await {
                Err(error)
                    if error.code() == Some(ErrorCode::VersionConflict)
                        && attempt < SETTINGS_UPDATE_ATTEMPTS =>
                {
                    attempt += 1;
                }
                outcome => return outcome,
            }
        }
    }

    async fn tenant_settings_with_tag(&self) -> Result<(TenantSettings, ETag)> {
        let builder = self.request(Method::GET, routes::TENANT_SETTINGS);
        let answer = self.send(builder, Call::metadata(Retry::Yes)).await?;
        let etag = answer
            .headers
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(ETag::from)
            .ok_or(ClientError::MissingHeader("ETag"))?;
        let settings =
            serde_json::from_slice(&answer.body).map_err(decode_error::<TenantSettings>)?;
        Ok((settings, etag))
    }

    /// Replaces every setting: a field left `None` reverts to the server default. Sent once.
    pub async fn set_tenant_settings(&self, settings: &TenantSettings) -> Result<TenantSettings> {
        let builder = self
            .request(Method::PUT, routes::TENANT_SETTINGS)
            .json(settings);
        self.json(builder, Call::metadata(Retry::No)).await
    }

    async fn delete_by_path(&self, route: &str, path: &FsPath) -> Result<()> {
        let builder = self.request(Method::DELETE, route).query(&path_query(path));
        self.send(builder, Call::metadata(Retry::No)).await?;
        Ok(())
    }
}
