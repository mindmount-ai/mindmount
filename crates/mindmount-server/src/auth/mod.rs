pub mod dev;
pub mod jwt;
pub mod open;

use std::sync::Arc;
use std::time::SystemTime;

use axum::http::HeaderMap;
use mindmount_proto::path::FsPath;

use crate::config::{AuthConfig, AuthMode};
use crate::error::{AppError, AppResult};

pub const ROOT_PRINCIPAL: &str = "root";
pub const MAX_TENANT_ID_BYTES: usize = 255;
/// The longest principal or actor name. ACL entries hold principals in their primary key,
/// whose btree rows have a size limit.
pub const MAX_NAME_BYTES: usize = 512;
const NAME_RULE: &str =
    "must be 1 to 512 bytes, with no control characters and no whitespace at either end";
const SCOPE_READ: &str = "fs:read";
const SCOPE_WRITE: &str = "fs:write";
const SCOPE_ADMIN: &str = "fs:admin";
const SCOPE_HISTORY: &str = "fs:history";
const SCOPE_VERSIONS: &str = "fs:versions";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Scopes {
    pub read: bool,
    pub write: bool,
    pub admin: bool,
    /// The change log and version lists: who, when, what, path, size and hash, no content.
    pub history: bool,
    /// Old content (`?at=` reads, point-in-time views, restore); implies `history`.
    pub versions: bool,
}

impl Scopes {
    pub fn parse(raw: &str) -> Self {
        let mut scopes = Self::default();
        for scope in raw.split_whitespace() {
            match scope {
                SCOPE_READ => scopes.read = true,
                SCOPE_WRITE => scopes.write = true,
                SCOPE_ADMIN => scopes.admin = true,
                SCOPE_HISTORY => scopes.history = true,
                SCOPE_VERSIONS => scopes.versions = true,
                _ => {}
            }
        }
        scopes
    }

    pub fn all() -> Self {
        Self {
            read: true,
            write: true,
            admin: true,
            history: true,
            versions: true,
        }
    }
}

/// What authentication establishes: the tenant the token or the tenant header names, by
/// its external id, the caller inside it, and the actor. The extractors resolve the external
/// id to a `TenantId` once; from then on only that id travels, so the tenant is never carried
/// in two forms.
#[derive(Debug, Clone)]
pub struct Identity {
    pub tenant_external_id: String,
    pub caller: Caller,
    /// Who acted for the principal: the token's `act.sub`, else the principal. It is recorded,
    /// never checked: access is the caller's alone, so it stays out of `Caller`.
    pub actor: String,
    /// The token's `exp`; `None` in open mode. A request is checked once, but a feed
    /// websocket outlives it and is closed at this time.
    pub expires_at: Option<SystemTime>,
}

/// Equal callers get equal answers: the change feed builds lines once per caller.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Caller {
    pub principal: String,
    pub groups: Vec<String>,
    pub scopes: Scopes,
    /// Allowed path prefixes from the token; `None` means unrestricted.
    pub paths: Option<Vec<FsPath>>,
}

impl Caller {
    /// Open mode: every scope and no path restriction
    pub fn root() -> Self {
        Self {
            principal: ROOT_PRINCIPAL.to_owned(),
            groups: Vec::new(),
            scopes: Scopes::all(),
            paths: None,
        }
    }

    /// Only the scope grants the bypass, never the principal's name.
    pub fn bypasses_acl(&self) -> bool {
        self.scopes.admin
    }

    pub fn require_read(&self) -> AppResult<()> {
        if self.scopes.read || self.bypasses_acl() {
            Ok(())
        } else {
            Err(AppError::forbidden("token lacks fs:read"))
        }
    }

    pub fn require_write(&self) -> AppResult<()> {
        if self.scopes.write || self.bypasses_acl() {
            Ok(())
        } else {
            Err(AppError::forbidden("token lacks fs:write"))
        }
    }

    pub fn require_admin(&self) -> AppResult<()> {
        if self.bypasses_acl() {
            Ok(())
        } else {
            Err(AppError::forbidden("token lacks fs:admin"))
        }
    }

    /// `fs:read` alone shows no history; `fs:versions` and `fs:admin` imply this scope.
    pub fn require_history(&self) -> AppResult<()> {
        if self.scopes.history || self.scopes.versions || self.bypasses_acl() {
            Ok(())
        } else {
            Err(AppError::forbidden("token lacks fs:history"))
        }
    }

    pub fn require_versions(&self) -> AppResult<()> {
        if self.scopes.versions || self.bypasses_acl() {
            Ok(())
        } else {
            Err(AppError::forbidden("token lacks fs:versions"))
        }
    }
}

#[async_trait::async_trait]
pub trait Authenticate: Send + Sync {
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Identity>;
    fn mode(&self) -> AuthMode;
}

pub(crate) fn is_valid_tenant_id(tenant: &str) -> bool {
    !tenant.is_empty() && tenant.trim() == tenant && tenant.len() <= MAX_TENANT_ID_BYTES
}

/// Why `name` cannot be a principal or an actor, as fixed text that never repeats the name;
/// `None` when it can. Whitespace at either end is refused, never trimmed, so a stored name is
/// the one the token carried.
pub(crate) fn name_rule_violation(name: &str) -> Option<&'static str> {
    let fits = !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name.trim() == name
        && !name.chars().any(char::is_control);
    (!fits).then_some(NAME_RULE)
}

pub async fn build_authenticator(config: &AuthConfig) -> anyhow::Result<Arc<dyn Authenticate>> {
    match config.mode {
        AuthMode::None => {
            tracing::warn!("AUTH MODE IS NONE: the API is fully open; every request runs as root");
            Ok(Arc::new(open::OpenAuthenticator))
        }
        AuthMode::Jwt => Ok(Arc::new(jwt::JwtAuthenticator::from_config(config).await?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(scope: &str) -> Caller {
        Caller {
            principal: "p".into(),
            groups: Vec::new(),
            scopes: Scopes::parse(scope),
            paths: None,
        }
    }

    /// (scope, may read history, may read old content)
    #[test]
    fn fs_versions_implies_fs_history_and_fs_admin_implies_both() {
        for (scope, history, versions) in [
            ("fs:read fs:write", false, false),
            ("fs:read fs:history", true, false),
            ("fs:versions", true, true),
            ("fs:admin", true, true),
        ] {
            let caller = caller(scope);
            assert_eq!(caller.require_history().is_ok(), history, "{scope}");
            assert_eq!(caller.require_versions().is_ok(), versions, "{scope}");
        }
    }

    #[test]
    fn name_rule_cases() {
        let longest = "n".repeat(MAX_NAME_BYTES);
        for name in ["alice", "claude-code", "a b", longest.as_str()] {
            assert_eq!(name_rule_violation(name), None, "{name:?}");
        }
        let too_long = "n".repeat(MAX_NAME_BYTES + 1);
        for name in [
            "",
            " alice",
            "alice ",
            "\u{a0}alice",
            "al\u{7}ice",
            "al\nice",
            too_long.as_str(),
        ] {
            assert!(name_rule_violation(name).is_some(), "{name:?}");
        }
        assert!(NAME_RULE.contains(&format!(" {MAX_NAME_BYTES} bytes")));
    }
}
