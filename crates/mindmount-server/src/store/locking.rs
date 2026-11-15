use std::marker::PhantomData;
use std::time::Duration;

use futures::future::BoxFuture;
use mindmount_proto::path::FsPath;
use sqlx::PgConnection;

use super::advisory_locks::lock_paths;
use super::resolver::{FollowFinal, Resolved, resolve};
use crate::app::AppState;
use crate::error::{AppError, AppResult};
use crate::store::ids::TenantId;

/// The spec's limit on resolving again when a link or ancestor moved between resolve and lock.
const MAX_RESOLVE_ATTEMPTS: usize = 3;
/// Retries back off exponentially from this delay, capped by `MAX_RESOLVE_ATTEMPTS`.
const RESOLVE_RETRY_BASE_DELAY: Duration = Duration::from_millis(10);

/// The paths a store write locks, and how it resolves and locks them in one transaction.
pub(crate) trait LockTarget {
    /// What the write sees once its paths are locked.
    type Locked;

    /// Resolves, locks, and resolves again. `None` when a physical path changed in between;
    /// the caller retries in a fresh transaction.
    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<Self::Locked>>;
}

/// One path: its physical path exclusive and its ancestors shared.
pub(crate) struct LockPath<'a> {
    pub path: &'a FsPath,
    pub follow: FollowFinal,
}

impl LockTarget for LockPath<'_> {
    type Locked = Resolved;

    async fn resolve_and_lock(
        &self,
        conn: &mut PgConnection,
        tenant: TenantId,
        max_hops: u8,
    ) -> AppResult<Option<Resolved>> {
        let first = resolve(conn, tenant, self.path, self.follow, max_hops).await?;
        lock_paths(
            conn,
            tenant,
            std::slice::from_ref(&first.physical),
            &first.physical.ancestors(),
        )
        .await?;
        let locked = resolve(conn, tenant, self.path, self.follow, max_hops).await?;
        Ok((locked.physical == first.physical).then_some(locked))
    }
}

/// What a write's body works with: the open transaction and what its target resolved to.
pub(crate) struct Locked<'c, 'env: 'c, V> {
    pub tx: &'c mut PgConnection,
    pub resolved: &'c V,
    /// Lets the body's future borrow from the caller (`'env`) for as long as it borrows the
    /// transaction (`'c`).
    env: PhantomData<&'c &'env ()>,
}

/// How a write's transaction plans its prepared statements.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Opening {
    /// Postgres chooses between custom and generic plans, as by default.
    Plain,
    /// Generic plans from the first call (`Db::tenant_tx_generic_plans`): for a batch
    /// without deletes, whose statements would otherwise be planned again on every call.
    GenericPlans,
}

/// How a body ends its transaction, with what it returns either way.
pub(crate) enum TxEnd<T> {
    Commit(T),
    RollBack(T),
}

impl<T> TxEnd<T> {
    /// Whether the transaction commits, and the body's value, which it returns either way.
    fn split(self) -> (bool, T) {
        match self {
            Self::Commit(value) => (true, value),
            Self::RollBack(value) => (false, value),
        }
    }
}

/// Runs `body` in a tenant transaction that holds the locks of `target`, and commits what it
/// did. A path that changed before its locks were taken starts over in a fresh transaction,
/// after a growing pause; `op` names the write in the error when every attempt saw a change.
/// An error from `body` drops the transaction, which rolls it back.
pub(crate) async fn with_locked_retry<'env, L: LockTarget, T: 'env>(
    state: &AppState,
    tenant: TenantId,
    target: L,
    op: &'static str,
    mut body: impl for<'c> FnMut(Locked<'c, 'env, L::Locked>) -> BoxFuture<'c, AppResult<T>>,
) -> AppResult<T> {
    with_locked_attempt(state, tenant, target, op, Opening::Plain, |locked| {
        let outcome = body(locked);
        Box::pin(async move { outcome.await.map(TxEnd::Commit) })
    })
    .await
}

/// `with_locked_retry` for a body that decides how its transaction ends: it commits on
/// `TxEnd::Commit` and rolls back on `TxEnd::RollBack`, and returns the body's value either
/// way. A body that finds it locked the wrong paths rolls back what it read and lets its
/// caller try again another way. Each transaction opens as `opening` says.
pub(crate) async fn with_locked_attempt<'env, L: LockTarget, T>(
    state: &AppState,
    tenant: TenantId,
    target: L,
    op: &'static str,
    opening: Opening,
    mut body: impl for<'c> FnMut(Locked<'c, 'env, L::Locked>) -> BoxFuture<'c, AppResult<TxEnd<T>>>,
) -> AppResult<T> {
    let max_hops = state.config.limits.links.max_link_hops;
    for attempt in 0..MAX_RESOLVE_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let mut tx = match opening {
            Opening::Plain => state.db.tenant_tx(tenant).await?,
            Opening::GenericPlans => state.db.tenant_tx_generic_plans(tenant).await?,
        };
        let Some(locked) = target.resolve_and_lock(&mut tx, tenant, max_hops).await? else {
            tx.rollback().await?;
            continue;
        };
        let end = body(Locked {
            tx: &mut tx,
            resolved: &locked,
            env: PhantomData,
        })
        .await?;
        let (commits, outcome) = end.split();
        if commits {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        return Ok(outcome);
    }
    Err(AppError::unavailable(format!(
        "the path kept changing during {op}; retry"
    )))
}

/// The pause before resolve attempt `attempt`: none before the first, then doubling from
/// `RESOLVE_RETRY_BASE_DELAY`.
fn resolve_retry_delay(attempt: usize) -> Duration {
    match attempt.checked_sub(1) {
        None => Duration::ZERO,
        Some(retry) => {
            RESOLVE_RETRY_BASE_DELAY * 2u32.saturating_pow(u32::try_from(retry).unwrap_or(u32::MAX))
        }
    }
}

async fn wait_before_attempt(attempt: usize) {
    if attempt > 0 {
        tokio::time::sleep(resolve_retry_delay(attempt)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_retries_back_off_exponentially() {
        let delays: Vec<u128> = (0..MAX_RESOLVE_ATTEMPTS)
            .map(|attempt| resolve_retry_delay(attempt).as_millis())
            .collect();
        assert_eq!(delays, vec![0, 10, 20]);
    }

    #[test]
    fn a_body_commits_or_rolls_back_and_keeps_its_value() {
        assert_eq!(TxEnd::Commit("done").split(), (true, "done"));
        assert_eq!(TxEnd::RollBack("again").split(), (false, "again"));
    }
}
