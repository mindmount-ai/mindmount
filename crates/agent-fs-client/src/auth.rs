use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

use reqwest::header::{AUTHORIZATION, HeaderValue};

use crate::error::{ClientError, Result};

#[derive(Clone)]
pub enum Auth {
    Bearer(String),
    /// A JWT read from this file: again when the file changes, and after a `401`.
    TokenFile(PathBuf),
    /// Open mode (`AGENT_FS_AUTH_MODE=none`). Without a principal the server treats the caller as root.
    Open {
        tenant: String,
        principal: Option<String>,
        groups: Vec<String>,
        scope: Option<String>,
    },
}

impl Auth {
    /// Open mode in `tenant`, as root: no principal, no groups, no scope.
    pub fn open(tenant: impl Into<String>) -> Self {
        Self::Open {
            tenant: tenant.into(),
            principal: None,
            groups: vec![],
            scope: None,
        }
    }

    /// Acts as `principal`. Only meaningful for open mode.
    #[must_use]
    pub fn as_principal(mut self, principal: impl Into<String>) -> Self {
        if let Self::Open {
            principal: slot, ..
        } = &mut self
        {
            *slot = Some(principal.into());
        }
        self
    }

    /// Acts with these groups. Only meaningful for open mode.
    #[must_use]
    pub fn with_groups<G: Into<String>>(mut self, groups: impl IntoIterator<Item = G>) -> Self {
        if let Self::Open { groups: slot, .. } = &mut self {
            *slot = groups.into_iter().map(Into::into).collect();
        }
        self
    }

    /// Narrows the caller's scope. Only meaningful for open mode.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        if let Self::Open { scope: slot, .. } = &mut self {
            *slot = Some(scope.into());
        }
        self
    }
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::TokenFile(path) => f.debug_tuple("TokenFile").field(path).finish(),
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

/// The token last read from an `Auth::TokenFile`, and the file time it was read at.
#[derive(Default)]
struct CachedToken {
    token: String,
    modified: Option<SystemTime>,
}

pub(crate) struct TokenFile {
    path: PathBuf,
    cached: Mutex<CachedToken>,
}

impl std::fmt::Debug for TokenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenFile")
            .field("path", &self.path)
            .finish()
    }
}

impl TokenFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            cached: Mutex::new(CachedToken::default()),
        }
    }

    /// The current token: read again when the file changed, or always when `force`. The file
    /// is a few hundred bytes, so the blocking read stays short.
    fn current(&self, force: bool) -> Result<String> {
        let modified = std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .map_err(ClientError::TokenFile)?;
        let mut cached = self.cached.lock().expect("token cache lock");
        if force || cached.modified != Some(modified) {
            let token = std::fs::read_to_string(&self.path).map_err(ClientError::TokenFile)?;
            *cached = CachedToken {
                token: token.trim().to_owned(),
                modified: Some(modified),
            };
        }
        Ok(cached.token.clone())
    }
}

/// The token-file authentication of one call: every attempt carries the current token, and a
/// `401` reads the file again, once.
pub(crate) struct AuthState<'a> {
    token_file: Option<&'a TokenFile>,
    reloaded: bool,
    force_reload: bool,
}

impl<'a> AuthState<'a> {
    pub(crate) fn new(token_file: Option<&'a TokenFile>) -> Self {
        Self {
            token_file,
            reloaded: false,
            force_reload: false,
        }
    }

    /// Sets the token file's `Authorization` header on one attempt's request. `Client::request`
    /// already set any static credentials.
    pub(crate) fn apply(&mut self, request: &mut reqwest::Request) -> Result<()> {
        let Some(file) = self.token_file else {
            return Ok(());
        };
        let token = file.current(std::mem::take(&mut self.force_reload))?;
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| ClientError::InvalidToken)?;
        request.headers_mut().insert(AUTHORIZATION, value);
        Ok(())
    }

    /// Whether to send again after a `401`, with the token file read again: true at most once.
    pub(crate) fn reload_after_401(&mut self) -> bool {
        if self.token_file.is_none() || self.reloaded {
            return false;
        }
        self.reloaded = true;
        self.force_reload = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_defaults_to_root_without_groups_or_scope() {
        let Auth::Open {
            tenant,
            principal,
            groups,
            scope,
        } = Auth::open("acme")
        else {
            panic!("not open mode");
        };
        assert_eq!(tenant, "acme");
        assert_eq!(principal, None);
        assert!(groups.is_empty());
        assert_eq!(scope, None);
    }

    #[test]
    fn builders_set_their_field_on_open_mode() {
        let auth = Auth::open("acme")
            .as_principal("ann")
            .with_groups(["a", "b"])
            .with_scope("fs:read");
        let Auth::Open {
            principal,
            groups,
            scope,
            ..
        } = auth
        else {
            panic!("not open mode");
        };
        assert_eq!(principal.as_deref(), Some("ann"));
        assert_eq!(groups, ["a", "b"]);
        assert_eq!(scope.as_deref(), Some("fs:read"));
    }

    #[test]
    fn builders_leave_other_modes_alone() {
        let auth = Auth::Bearer("t".into())
            .as_principal("ann")
            .with_groups(["g"])
            .with_scope("s");
        assert!(matches!(auth, Auth::Bearer(token) if token == "t"));
    }
}
