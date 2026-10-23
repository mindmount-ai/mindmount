pub mod files;
pub mod headers;

use axum::Router;
use axum::routing::put;

use crate::app::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/files/{*path}", put(files::put_file))
}
