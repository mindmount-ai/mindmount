use std::time::Instant;

use sqlx::PgConnection;

use crate::config::SearchLimits;
use crate::error::{AppError, AppResult, DbContext, is_statement_timeout};

/// When a search, tree walk or change-log read that starts now must stop.
pub fn search_deadline(limits: &SearchLimits) -> Instant {
    Instant::now() + limits.search_time_budget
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
        .await
        .db("limit_statement_time")?;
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

/// A statement timeout that a shared helper already turned into an `AppError`. `From<sqlx::Error>`
/// marks it, so a pool timeout or any other 503 is not mistaken for a spent budget.
pub fn ran_out_of_time(error: &AppError) -> bool {
    error.is_statement_timeout()
}
