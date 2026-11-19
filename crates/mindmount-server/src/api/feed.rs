//! `GET /v1/feed`, the change feed's websocket (spec Design §2, "The wire").

use std::time::SystemTime;

use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;

use crate::api::extract::{ReadScope, Tenant};
use crate::app::AppState;
use crate::auth::Identity;
use crate::auth::jwt::INVALID_OR_EXPIRED;
use crate::error::{AppError, AppResult};
use crate::feed::connection::{self, Accepted};
use crate::openapi::error_responses::{Forbidden, Unavailable};

/// Opens the feed: any token that can read may. A draining instance, or one at
/// `feed.max_connections`, answers `503 unavailable` before the upgrade; the mount stays on
/// its 1 s rule and tries again with backoff. The scope is checked before the upgrade
/// headers, so a token that cannot read gets `403` whatever it sends. A token past its `exp`
/// gets `401`, as an expired token does on any route, even inside the clock-skew leeway the
/// other routes allow: its connection would close with 1008 at once.
#[utoipa::path(
    get, path = "/v1/feed",
    responses(
        (status = 101, description = "Switched to the feed websocket: JSON text frames, `hello` first (spec: the change feed, \"The wire\")"),
        Forbidden,
        Unavailable,
    ),
    tag = "feed"
)]
pub async fn feed_handler(
    State(state): State<AppState>,
    ReadScope(Tenant {
        id: tenant, caller, ..
    }): ReadScope,
    identity: Identity,
    upgrade: WebSocketUpgrade,
) -> AppResult<Response> {
    let expires_at = identity.expires_at;
    if expires_at.is_some_and(|at| at <= SystemTime::now()) {
        return Err(AppError::unauthenticated(INVALID_OR_EXPIRED));
    }
    if state.is_shutting_down() {
        return Err(AppError::unavailable("the instance is draining"));
    }
    let Some(admission) = state.feed.admit(state.config.feed.max_connections) else {
        return Err(AppError::unavailable(
            "the instance serves as many feeds as it may",
        ));
    };
    let hello = state.feed.hello_cursor(state.db.pool()).await?;
    let accepted = Accepted {
        tenant,
        caller,
        expires_at,
        hello,
        admission,
    };
    let max_message = connection::max_message_bytes(&state.config.feed);
    Ok(upgrade
        .max_message_size(max_message)
        .max_frame_size(max_message)
        .on_upgrade(move |socket| connection::serve(state, socket, accepted)))
}
