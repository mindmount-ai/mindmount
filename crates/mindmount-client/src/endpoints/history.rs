use bytes::Bytes;
use mindmount_proto::api::{
    AnchorsResponse, ChangesResponse, PastEntry, PastListResponse, PurgeRequest, PurgeResponse,
    RestoreRequest, RestoreResponse, VersionsResponse,
};
use mindmount_proto::ids::{ChangeId, NodeId};
use mindmount_proto::path::FsPath;
use mindmount_proto::wire::{
    AnchorsQuery, At, ChangesQuery, ListQuery, StatQuery, VersionsQuery, routes,
};
use reqwest::Method;

use crate::error::Result;
use crate::transport::{Call, Client, Retry};

/// Which file `versions` answers for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionsTarget {
    /// The file now at this path.
    Path(FsPath),
    /// The file with this id, a deleted one too.
    Node(NodeId),
}

/// Who the change log is filtered by: only the changes made under `principal` and done by
/// `actor`, each when given.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChangesFilter<'a> {
    pub principal: Option<&'a str>,
    pub actor: Option<&'a str>,
}

impl ChangesFilter<'_> {
    /// Whether any name is given.
    pub fn is_set(&self) -> bool {
        self.principal.is_some() || self.actor.is_some()
    }
}

impl Client {
    /// One page of the change log for `path` (its subtree with `recursive`), newest first,
    /// only the changes `filter` selects.
    /// Retried on transient failures, within `search_timeout`.
    pub async fn changes(
        &self,
        path: &FsPath,
        recursive: bool,
        limit: Option<usize>,
        filter: &ChangesFilter<'_>,
    ) -> Result<ChangesResponse> {
        let query = ChangesQuery {
            path: path.clone(),
            recursive,
            since: None,
            until: None,
            principal: filter.principal.map(str::to_owned),
            actor: filter.actor.map(str::to_owned),
            op: None,
            cursor: None,
            limit,
        };
        let builder = self.request(Method::GET, routes::CHANGES).query(&query);
        self.json(builder, Call::search(Retry::Yes)).await
    }

    /// The file as it was at `at`, whole. Retried on transient failures; `NotFound` when the
    /// path had no history then.
    pub async fn get_file_at(&self, path: &FsPath, at: At) -> Result<Bytes> {
        let url = format!("{}{}", routes::FILES_PREFIX, path.to_url_tail());
        let builder = self
            .request(Method::GET, &url)
            .query(&[("at", at.to_string())]);
        Ok(self.send(builder, Call::stall(Retry::Yes)).await?.body)
    }

    /// The entry at `path` as it was at `at`. Retried on transient failures.
    pub async fn stat_at(&self, path: &FsPath, at: At) -> Result<PastEntry> {
        let query = StatQuery {
            path: path.clone(),
            at: Some(at),
        };
        let builder = self.request(Method::GET, routes::STAT).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// One page of the folder as it was at `at`, from `cursor` (the previous page's
    /// `next_cursor`). Retried on transient failures.
    pub async fn list_at(
        &self,
        path: &FsPath,
        at: At,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<PastListResponse> {
        let query = ListQuery {
            path: path.clone(),
            cursor: cursor.map(str::to_owned),
            limit,
            at: Some(at),
        };
        let builder = self.request(Method::GET, routes::LIST).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Every entry of the folder as it was at `at`, following `next_cursor` until it is `None`
    /// (a page may be short while it is set).
    pub async fn list_all_at(&self, path: &FsPath, at: At) -> Result<Vec<PastEntry>> {
        let mut entries = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self.list_at(path, at, cursor.as_deref(), None).await?;
            entries.extend(page.entries);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    /// One page of a file's versions, newest first, from before `cursor`. Retried on
    /// transient failures.
    pub async fn versions(
        &self,
        target: &VersionsTarget,
        cursor: Option<ChangeId>,
        limit: Option<usize>,
    ) -> Result<VersionsResponse> {
        let (path, node_id) = match target {
            VersionsTarget::Path(path) => (Some(path.clone()), None),
            VersionsTarget::Node(node_id) => (None, Some(*node_id)),
        };
        let query = VersionsQuery {
            path,
            node_id,
            cursor,
            limit,
        };
        let builder = self.request(Method::GET, routes::VERSIONS).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Writes what was at `request.path` at `request.at` back. Sent once; `AlreadyExists` when
    /// the destination is taken and `overwrite` is not set.
    pub async fn restore(&self, request: &RestoreRequest) -> Result<RestoreResponse> {
        let builder = self.request(Method::POST, routes::RESTORE).json(request);
        self.json(builder, Call::search(Retry::No)).await
    }

    /// One page of the anchors at or below `path`, from after `cursor`. Retried on transient
    /// failures.
    pub async fn anchors(
        &self,
        path: &FsPath,
        cursor: Option<&FsPath>,
        limit: Option<usize>,
    ) -> Result<AnchorsResponse> {
        let query = AnchorsQuery {
            path: path.clone(),
            cursor: cursor.cloned(),
            limit,
        };
        let builder = self.request(Method::GET, routes::ANCHORS).query(&query);
        self.json(builder, Call::metadata(Retry::Yes)).await
    }

    /// Removes past versions under `request.path`, or with `dry_run` only counts them. A
    /// dry run is retried on transient failures; a purge is sent once.
    pub async fn purge(&self, request: &PurgeRequest) -> Result<PurgeResponse> {
        let builder = self
            .request(Method::POST, routes::HISTORY_PURGE)
            .json(request);
        let retry = if request.dry_run {
            Retry::Yes
        } else {
            Retry::No
        };
        self.json(builder, Call::search(retry)).await
    }
}
