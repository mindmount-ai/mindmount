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
    /// Open mode (`MINDMOUNT_AUTH_MODE=none`).
    Open(OpenIdentity),
}

/// Who an open-mode client acts as. Groups belong to a principal: the server refuses the groups
/// header without the principal header, so this type cannot hold one without the other.
#[derive(Debug, Clone)]
pub struct OpenIdentity {
    pub tenant: String,
    /// `None`: root, which the ACL does not apply to.
    pub principal: Option<OpenPrincipal>,
}

#[derive(Debug, Clone)]
pub struct OpenPrincipal {
    pub name: String,
    pub groups: Vec<String>,
}

impl Auth {
    /// Open mode in `tenant`, as root: no principal and no groups.
    pub fn open(tenant: impl Into<String>) -> Self {
        Self::Open(OpenIdentity {
            tenant: tenant.into(),
            principal: None,
        })
    }

    /// Open mode in `tenant` as `principal`, in `groups`.
    pub fn open_as(
        tenant: impl Into<String>,
        principal: impl Into<String>,
        groups: &[&str],
    ) -> Self {
        Self::Open(OpenIdentity {
            tenant: tenant.into(),
            principal: Some(OpenPrincipal {
                name: principal.into(),
                groups: groups.iter().map(|group| (*group).to_owned()).collect(),
            }),
        })
    }
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::TokenFile(path) => f.debug_tuple("TokenFile").field(path).finish(),
            Self::Open(identity) => f.debug_tuple("Open").field(identity).finish(),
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
