use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::app::AppState;
use crate::error::AppError;

/// Holds one of `limits.batch.buffered_body_concurrency` slots until the handler ends. A
/// buffered body costs about twice its size in memory until then, so only a few run at once,
/// and a request waits a short, bounded time for its turn rather than in an unbounded queue.
/// Its refusals are `not_started`: they come before the handler, so the request did nothing.
pub async fn limit_buffered_bodies(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let wait = state.config.limits.batch.buffered_body_wait;
    let acquired =
        tokio::time::timeout(wait, Arc::clone(&state.buffered_bodies).acquire_owned()).await;
    let _permit = match acquired {
        Err(_) => {
            return AppError::unavailable("too many requests are buffering a body; retry")
                .not_started()
                .into_response();
        }
        Ok(Err(_)) => {
            return AppError::unavailable("server shutting down")
                .not_started()
                .into_response();
        }
        Ok(Ok(permit)) => permit,
    };
    next.run(request).await
}
