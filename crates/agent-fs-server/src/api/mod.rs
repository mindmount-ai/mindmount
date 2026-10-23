pub mod admin;
pub mod batch;
pub mod browse;
pub mod files;
pub mod headers;
pub mod tree_ops;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, patch, post, put};

use crate::app::AppState;
use crate::config::Limits;

/// Room for an edit's JSON framing and escaping beyond its `old` and `new` texts.
const EDIT_BODY_OVERHEAD_BYTES: usize = 64 * 1024;

/// An edit carries `old` and `new`, each up to the editable size, so that an oversize edit
/// is answered by the edit itself rather than by the body limit.
fn edit_body_limit(limits: &Limits) -> usize {
    usize::try_from(limits.edit_blob_max_bytes)
        .unwrap_or(usize::MAX)
        .saturating_mul(2)
        .saturating_add(EDIT_BODY_OVERHEAD_BYTES)
}

pub fn routes(limits: &Limits) -> Router<AppState> {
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
        .route(
            "/v1/edit",
            post(tree_ops::edit_handler).layer(DefaultBodyLimit::max(edit_body_limit(limits))),
        )
        .route("/v1/metadata", patch(tree_ops::metadata_handler))
        .route("/v1/move", post(tree_ops::move_handler))
        .route("/v1/delete-folder", post(tree_ops::delete_folder_handler))
        .route(
            "/v1/write-batch",
            post(batch::write_batch_handler)
                .layer(DefaultBodyLimit::max(limits.write_batch_max_bytes)),
        )
}
