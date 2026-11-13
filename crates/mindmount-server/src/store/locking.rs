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

/// Attempts of one locked write: the spec's limit on resolving again when a link or ancestor
/// moved between resolve and lock, which also bounds the runs again after a deadlock or a
/// serialization failure.
const MAX_LOCKED_ATTEMPTS: usize = 3;
/// Retries back off exponentially from this delay.
const RETRY_BASE_DELAY: Duration = Duration::from_millis(10);
/// The longest pause between two attempts.
const RETRY_MAX_DELAY: Duration = Duration::from_millis(100);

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

/// Runs `body` in a tenant transaction that holds the locks of `target`, and commits what it
/// did. Starts over in a fresh transaction, after a growing pause, when a path changed before
/// its locks were taken, or when the database ended the transaction in a deadlock or a
/// serialization failure: writers that lock nodes by id and writers that lock them by path
/// can wait on each other, and the database then cancels one of them. The whole body runs
/// again, so it must not keep state from an earlier attempt. `op` names the write in the
/// error when every attempt saw a change; a conflict on the last attempt answers its own
/// `unavailable` error. An error from `body` drops the transaction, which rolls it back.
pub(crate) async fn with_locked_retry<'env, L: LockTarget, T>(
    state: &AppState,
    tenant: TenantId,
    target: L,
    op: &'static str,
    mut body: impl for<'c> FnMut(Locked<'c, 'env, L::Locked>) -> BoxFuture<'c, AppResult<T>>,
) -> AppResult<T> {
    let max_hops = state.config.limits.links.max_link_hops;
    for attempt in 0..MAX_LOCKED_ATTEMPTS {
        wait_before_attempt(attempt).await;
        let ran: AppResult<Option<T>> = async {
            let mut tx = state.db.tenant_tx(tenant).await?;
            let Some(locked) = target.resolve_and_lock(&mut tx, tenant, max_hops).await? else {
                tx.rollback().await?;
                return Ok(None);
            };
            let outcome = body(Locked {
                tx: &mut tx,
                resolved: &locked,
                env: PhantomData,
            })
            .await?;
            tx.commit().await?;
            Ok(Some(outcome))
        }
        .await;
        match ran {
            Ok(Some(outcome)) => return Ok(outcome),
            Ok(None) => {}
            Err(error) if error.is_transaction_conflict() && attempt + 1 < MAX_LOCKED_ATTEMPTS => {
                tracing::debug!(error = %error.report(), op, "transaction conflict; running it again");
            }
            Err(error) => return Err(error),
        }
    }
    Err(AppError::unavailable(format!(
        "the path kept changing during {op}; retry"
    )))
}

/// The pause before attempt `attempt`: none before the first, then doubling from
/// `RETRY_BASE_DELAY`, never over `RETRY_MAX_DELAY`.
fn retry_delay(attempt: usize) -> Duration {
    match attempt.checked_sub(1) {
        None => Duration::ZERO,
        Some(retry) => RETRY_BASE_DELAY
            .saturating_mul(2u32.saturating_pow(u32::try_from(retry).unwrap_or(u32::MAX)))
            .min(RETRY_MAX_DELAY),
    }
}

async fn wait_before_attempt(attempt: usize) {
    if attempt > 0 {
        tokio::time::sleep(retry_delay(attempt)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_exponentially_up_to_the_cap() {
        let delays: Vec<u128> = (0..MAX_LOCKED_ATTEMPTS)
            .map(|attempt| retry_delay(attempt).as_millis())
            .collect();
        assert_eq!(delays, vec![0, 10, 20]);
        assert_eq!(retry_delay(10), RETRY_MAX_DELAY);
        assert_eq!(retry_delay(usize::MAX), RETRY_MAX_DELAY);
    }
}
