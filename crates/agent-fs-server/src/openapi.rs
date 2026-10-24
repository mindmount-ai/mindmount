use utoipa::OpenApi;

use crate::api::{admin, batch, browse, files, history, search, tree_ops};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "agent-fs",
        description = "Multi-tenant file service for agents"
    ),
    paths(
        files::get_file,
        files::head_file,
        files::put_file,
        files::delete_file_handler,
        files::append_file,
        browse::stat,
        browse::list,
        admin::get_settings,
        admin::put_settings,
        admin::read_acl,
        admin::put_acl,
        admin::delete_acl,
        admin::readable_ids,
        admin::put_anchor_handler,
        admin::delete_anchor_handler,
        admin::create_link_handler,
        admin::delete_link_handler,
        tree_ops::move_handler,
        tree_ops::delete_folder_handler,
        tree_ops::edit_handler,
        tree_ops::metadata_handler,
        batch::write_batch_handler,
        batch::read_batch_handler,
        batch::lookup_handler,
        search::glob_handler,
        search::grep_handler,
        search::tree_handler,
        history::changes_handler,
        history::versions_handler,
        history::restore_handler,
    )
)]
pub struct ApiDoc;

pub async fn openapi_json() -> axum::Json<utoipa::openapi::OpenApi> {
    axum::Json(ApiDoc::openapi())
}
