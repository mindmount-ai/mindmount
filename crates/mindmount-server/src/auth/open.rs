use axum::http::HeaderMap;
use mindmount_proto::wire::TENANT_HEADER;

use super::{Authenticate, Caller, Identity, ROOT_PRINCIPAL, is_valid_tenant_id};
use crate::config::AuthMode;
use crate::error::{AppError, AppResult};
use crate::header_text::text_header;

pub const DEFAULT_TENANT: &str = "default";

pub struct OpenAuthenticator;

#[async_trait::async_trait]
impl Authenticate for OpenAuthenticator {
    async fn authenticate(&self, headers: &HeaderMap) -> AppResult<Identity> {
        let tenant =
            text_header(headers, TENANT_HEADER)?.unwrap_or_else(|| DEFAULT_TENANT.to_owned());
        if !is_valid_tenant_id(&tenant) {
            return Err(AppError::invalid_request("invalid tenant header"));
        }
        Ok(Identity {
            tenant_external_id: tenant,
            caller: Caller::root(),
            actor: ROOT_PRINCIPAL.to_owned(),
            expires_at: None,
        })
    }

    fn mode(&self) -> AuthMode {
        AuthMode::None
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue};
    use mindmount_proto::error::ErrorCode;

    use super::*;
    use crate::auth::{Authenticate, ROOT_PRINCIPAL};

    #[tokio::test]
    async fn no_headers_is_root_in_the_default_tenant() {
        let identity = OpenAuthenticator
            .authenticate(&HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(identity.caller.principal, ROOT_PRINCIPAL);
        assert_eq!(identity.tenant_external_id, DEFAULT_TENANT);
        assert!(identity.caller.bypasses_acl());
    }

    #[tokio::test]
    async fn tenant_header_selects_the_tenant_and_the_caller_is_root() {
        let mut headers = HeaderMap::new();
        headers.insert(TENANT_HEADER, HeaderValue::from_static("acme"));
        let identity = OpenAuthenticator.authenticate(&headers).await.unwrap();
        assert_eq!(identity.tenant_external_id, "acme");
        assert!(identity.caller.bypasses_acl());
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
            let error = OpenAuthenticator
                .authenticate(&headers)
                .await
                .expect_err("rejected");
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{tenant:?}");
        }
    }
}
