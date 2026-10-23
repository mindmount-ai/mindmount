pub mod files;
pub mod headers;

use axum::Router;
use axum::routing::get;

use crate::app::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/v1/files/{*path}",
        get(files::get_file)
            .head(files::head_file)
            .put(files::put_file),
    )
}
