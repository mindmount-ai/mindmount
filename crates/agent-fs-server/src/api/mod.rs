pub mod admin;
pub mod browse;
pub mod files;
pub mod headers;
pub mod tree_ops;

use axum::Router;
use axum::routing::{get, patch, post, put};

use crate::app::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/files/{*path}",
            get(files::get_file)
                .head(files::head_file)
                .put(files::put_file)
                .delete(files::delete_file_handler),
        )
        .route("/v1/stat", get(browse::stat))
        .route("/v1/list", get(browse::list))
        .route(
            "/v1/tenant/settings",
            get(admin::get_settings).put(admin::put_settings),
        )
        .route(
            "/v1/acl",
            get(admin::read_acl)
                .put(admin::put_acl)
                .delete(admin::delete_acl),
        )
        .route("/v1/acl/readable-ids", get(admin::readable_ids))
        .route(
            "/v1/anchors",
            put(admin::put_anchor_handler).delete(admin::delete_anchor_handler),
        )
        .route(
            "/v1/links",
            post(admin::create_link_handler).delete(admin::delete_link_handler),
        )
        .route("/v1/edit", post(tree_ops::edit_handler))
        .route("/v1/metadata", patch(tree_ops::metadata_handler))
        .route("/v1/move", post(tree_ops::move_handler))
        .route("/v1/delete-folder", post(tree_ops::delete_folder_handler))
}
