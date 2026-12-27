pub mod admin;
pub mod batch;
pub mod browse;
pub mod buffered;
pub mod extract;
pub mod feed;
pub mod files;
pub mod headers;
pub mod history;
pub mod idempotency;
pub mod patch;
pub mod responses;
pub mod search;
pub mod tree_ops;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, patch, post};
use mindmount_proto::limits::{BATCH_MAX_BYTES, BATCH_OVERHEAD_BYTES};
use mindmount_proto::path::MAX_PATH_BYTES;
use mindmount_proto::wire::routes;

use crate::app::AppState;
use crate::config::Limits;

/// Room for JSON framing and escaping beyond the texts and paths a request carries.
const JSON_BODY_OVERHEAD_BYTES: usize = 64 * 1024;

/// An edit carries `old` and `new`, each up to the editable size, so that an oversize edit
/// is answered by the edit itself rather than by the body limit.
fn edit_body_limit(limits: &Limits) -> usize {
    usize::try_from(limits.upload.edit_blob_max_bytes)
        .unwrap_or(usize::MAX)
        .saturating_mul(2)
        .saturating_add(JSON_BODY_OVERHEAD_BYTES)
}

/// Room for a full `read-batch` or `lookup` request (`batch_max_paths` paths of the longest
/// size, which also covers ids and external keys), so that every request within the item
/// limit reaches the endpoint.
fn read_batch_body_limit(limits: &Limits) -> usize {
    limits
        .batch
        .batch_max_paths
        .saturating_mul(MAX_PATH_BYTES)
        .saturating_add(JSON_BODY_OVERHEAD_BYTES)
}

pub fn routes(state: &AppState) -> Router<AppState> {
    let limits = &state.config.limits;
    let buffered =
        || middleware::from_fn_with_state(state.clone(), buffered::limit_buffered_bodies);
    Router::new()
        .route(
            routes::FILES_PATTERN,
            get(files::get_file)
                .head(files::head_file)
                .put(files::put_file)
                .delete(files::delete_file_handler)
                .patch(patch::patch_file),
        )
        .route(routes::STAT, get(browse::stat))
        .route(routes::LIST, get(browse::list))
        .route(routes::GLOB, post(search::glob_handler))
        .route(routes::GREP, post(search::grep_handler))
        .route(routes::TREE, get(search::tree_handler))
        .route(routes::CHANGES, get(history::changes_handler))
        .route(routes::FEED, get(feed::feed_handler))
        .route(routes::VERSIONS, get(history::versions_handler))
        .route(routes::RESTORE, post(history::restore_handler))
        .route(routes::HISTORY_PURGE, post(history::purge_handler))
        .route(
            routes::TENANT_SETTINGS,
            get(admin::get_settings).put(admin::put_settings),
        )
        .route(
            routes::ACL,
            get(admin::read_acl)
                .put(admin::put_acl)
                .delete(admin::delete_acl),
        )
        .route(routes::READABLE_IDS, get(admin::readable_ids))
        .route(
            routes::ANCHORS,
            get(admin::list_anchors_handler)
                .put(admin::put_anchor_handler)
                .delete(admin::delete_anchor_handler),
        )
        .route(
            routes::LINKS,
            post(admin::create_link_handler).delete(admin::delete_link_handler),
        )
        .route(
            routes::EDIT,
            post(tree_ops::edit_handler)
                .layer(DefaultBodyLimit::max(edit_body_limit(limits)))
                .layer(buffered()),
        )
        .route(routes::METADATA, patch(tree_ops::metadata_handler))
        .route(routes::EXECUTABLE, patch(tree_ops::executable_handler))
        .route(routes::MOVE, post(tree_ops::move_handler))
        .route(routes::DELETE_FOLDER, post(tree_ops::delete_folder_handler))
        .route(
            routes::BATCH,
            post(batch::batch_handler)
                .layer(DefaultBodyLimit::max(
                    BATCH_MAX_BYTES + BATCH_OVERHEAD_BYTES,
                ))
                .layer(buffered()),
        )
        .route(
            routes::READ_BATCH,
            post(batch::read_batch_handler)
                .layer(DefaultBodyLimit::max(read_batch_body_limit(limits))),
        )
        .route(
            routes::LOOKUP,
            post(batch::lookup_handler).layer(DefaultBodyLimit::max(read_batch_body_limit(limits))),
        )
}
