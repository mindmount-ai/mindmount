use axum::http::HeaderMap;

use super::{Authenticate, Caller, Scopes, is_valid_tenant_id};
use crate::config::AuthMode;
use crate::error::{AppError, AppResult};

pub const TENANT_HEADER: &str = "x-agent-fs-tenant";
pub const PRINCIPAL_HEADER: &str = "x-agent-fs-principal";
pub const GROUPS_HEADER: &str = "x-agent-fs-groups";
pub const SCOPE_HEADER: &str = "x-agent-fs-scope";
pub const DEFAULT_TENANT: &str = "default";
const DEFAULT_IDENTITY_SCOPE: &str = "fs:read fs:write";

pub struct OpenAuthenticator;

fn header<'a>(headers: &'a HeaderMap, name: &str) -> AppResult<Option<&'a str>> {
    headers
        .get(name)
        .map(|value| {
            value
                .to_str()
                .map_err(|_| AppError::invalid_request(format!("{name} must be ASCII")))
        })
        .transpose()
}

#[async_trait::async_trait]
impl Authenticate for OpenAuthenticator {
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Caller> {
        let tenant = header(headers, TENANT_HEADER)?
            .unwrap_or(DEFAULT_TENANT)
            .to_owned();
        if !is_valid_tenant_id(&tenant) {
            return Err(AppError::invalid_request("invalid tenant header"));
        }
        let groups_header = header(headers, GROUPS_HEADER)?;
        let scope_header = header(headers, SCOPE_HEADER)?;
        let Some(principal) = header(headers, PRINCIPAL_HEADER)? else {
            if groups_header.is_some() || scope_header.is_some() {
                return Err(AppError::invalid_request(format!(
                    "{GROUPS_HEADER} and {SCOPE_HEADER} require {PRINCIPAL_HEADER}"
                )));
            }
            return Ok(Caller::root(tenant));
        };
        let groups = groups_header
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|g| !g.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let scopes = Scopes::parse(scope_header.unwrap_or(DEFAULT_IDENTITY_SCOPE));
        Ok(Caller {
            tenant,
            principal: principal.to_owned(),
            groups,
            scopes,
            paths: None,
            root: false,
        })
    }

    fn mode(&self) -> AuthMode {
        AuthMode::None
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};

    use super::*;
    use crate::auth::Authenticate;

    #[tokio::test]
    async fn no_headers_is_root_in_the_default_tenant() {
        let caller = OpenAuthenticator
            .authenticate(&HeaderMap::new())
            .await
            .unwrap();
        assert!(caller.root);
        assert_eq!(caller.tenant, DEFAULT_TENANT);
        assert!(caller.bypasses_acl());
    }

    #[tokio::test]
    async fn identity_headers_behave_like_claims() {
        let mut headers = HeaderMap::new();
        headers.insert(TENANT_HEADER, HeaderValue::from_static("acme"));
        headers.insert(PRINCIPAL_HEADER, HeaderValue::from_static("alice"));
        headers.insert(GROUPS_HEADER, HeaderValue::from_static("team_a, team_b"));
        headers.insert(SCOPE_HEADER, HeaderValue::from_static("fs:read"));
        let caller = OpenAuthenticator.authenticate(&headers).await.unwrap();
        assert!(!caller.root);
        assert_eq!(caller.principal, "alice");
        assert_eq!(
            caller.groups,
            vec!["team_a".to_string(), "team_b".to_string()]
        );
        assert!(caller.scopes.read && !caller.scopes.write);
        assert!(caller.require_write().is_err());
    }

    #[tokio::test]
    async fn principal_without_scope_header_gets_read_and_write() {
        let mut headers = HeaderMap::new();
        headers.insert(PRINCIPAL_HEADER, HeaderValue::from_static("bob"));
        let caller = OpenAuthenticator.authenticate(&headers).await.unwrap();
        assert!(caller.scopes.read && caller.scopes.write && !caller.scopes.admin);
    }

    #[tokio::test]
    async fn groups_or_scope_without_a_principal_are_rejected() {
        for name in [GROUPS_HEADER, SCOPE_HEADER] {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_static("fs:admin"));
            assert!(
                OpenAuthenticator.authenticate(&headers).await.is_err(),
                "{name} without principal"
            );
        }
    }

    #[tokio::test]
    async fn oversized_or_blank_tenant_is_rejected() {
        for tenant in [
            "",
            "   ",
            " acme",
            "acme ",
            &"t".repeat(crate::auth::MAX_TENANT_ID_BYTES + 1),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(TENANT_HEADER, HeaderValue::from_str(tenant).unwrap());
            assert!(OpenAuthenticator.authenticate(&headers).await.is_err());
        }
    }
}
