use uuid::Uuid;

use crate::auth::Caller;
use crate::store::access::Access;
use crate::store::audit::RequestContext;
use crate::store::ids::TenantId;

/// One change a caller makes in one tenant, with the audit context its rows record. The API
/// layer builds it (the `Mutation` extractor) and store entry points take it whole, so the
/// tenant, the caller and the context travel together and cannot be mixed up.
#[derive(Debug, Clone)]
pub struct Operation {
    pub tenant: TenantId,
    pub caller: Caller,
    pub ctx: RequestContext,
}

impl Operation {
    /// The same operation, recorded under `key` so a retry can replay it.
    pub fn with_idempotency_key(self, key: Option<Uuid>) -> Self {
        Self {
            ctx: self.ctx.with_idempotency_key(key),
            ..self
        }
    }

    /// The caller's permission checks in this tenant, for one transaction.
    pub(crate) fn access(&self) -> Access<'_> {
        Access::new(self.tenant, &self.caller)
    }
}
