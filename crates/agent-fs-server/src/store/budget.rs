use std::time::{Duration, Instant};

use agent_fs_proto::error::ErrorCode;
use sqlx::PgConnection;

use crate::config::Limits;
use crate::error::{AppError, AppResult};

const STATEMENT_TIMEOUT_SQLSTATE: &str = "57014";

/// When a search, tree walk or change-log read that starts now must stop.
pub fn search_deadline(limits: &Limits) -> Instant {
    Instant::now() + Duration::from_millis(limits.search_time_budget_ms)
}

/// Whether time is left in a search budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetOutcome {
    Within,
    Exceeded,
}

/// Caps every following statement in this transaction at the time left in the search
/// budget, so a slow scan can't outlive it. `Exceeded` when the budget is already spent.
pub async fn limit_statement_time(
    conn: &mut PgConnection,
    deadline: Instant,
) -> AppResult<BudgetOutcome> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Ok(BudgetOutcome::Exceeded);
    }
    let millis = left.as_millis().max(1).to_string();
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(millis)
        .execute(&mut *conn)
        .await?;
    Ok(BudgetOutcome::Within)
}

/// Tells a statement timeout (the budget ran out mid-query: `None`) apart from real errors.
/// After a timeout the transaction is aborted; the caller stops and rolls back.
pub fn within_budget<T>(result: Result<T, sqlx::Error>) -> AppResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_statement_timeout(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn is_statement_timeout(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == STATEMENT_TIMEOUT_SQLSTATE)
}

/// A statement timeout already turned into an `AppError` (a 503) by a shared helper.
pub fn ran_out_of_time(error: &AppError, deadline: Instant) -> bool {
    error.code == ErrorCode::Unavailable && Instant::now() >= deadline
}
