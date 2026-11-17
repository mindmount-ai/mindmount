use utoipa::OpenApi;

use crate::api::{admin, batch, browse, feed, files, history, patch, search, tree_ops};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "mindmount",
        description = "Multi-tenant file service for agents"
    ),
    paths(
        files::get_file,
        files::head_file,
        files::put_file,
        files::delete_file_handler,
        patch::patch_file,
        browse::stat,
        browse::list,
        admin::get_settings,
        admin::put_settings,
        admin::read_acl,
        admin::put_acl,
        admin::delete_acl,
        admin::readable_ids,
        admin::list_anchors_handler,
        admin::put_anchor_handler,
        admin::delete_anchor_handler,
        admin::create_link_handler,
        admin::delete_link_handler,
        tree_ops::move_handler,
        tree_ops::delete_folder_handler,
        tree_ops::edit_handler,
        tree_ops::metadata_handler,
        batch::batch_handler,
        batch::read_batch_handler,
        batch::lookup_handler,
        search::glob_handler,
        search::grep_handler,
        search::tree_handler,
        history::changes_handler,
        history::versions_handler,
        history::restore_handler,
        history::purge_handler,
        feed::feed_handler,
    ),
    components(schemas(
        mindmount_proto::types::Manifest,
        mindmount_proto::types::WrittenWithManifest
    ))
)]
pub struct ApiDoc;

/// The error responses the handlers document, each an `ApiError` body. A handler lists the
/// ones it can answer with, e.g. `responses((status = 200, ..), NotFound, Conflict)`.
pub mod error_responses {
    use mindmount_proto::error::ApiError;
    use utoipa::IntoResponses;

    #[derive(IntoResponses)]
    #[response(status = 400)]
    pub struct BadRequest(pub ApiError);

    #[derive(IntoResponses)]
    #[response(status = 403)]
    pub struct Forbidden(pub ApiError);

    #[derive(IntoResponses)]
    #[response(status = 404)]
    pub struct NotFound(pub ApiError);

    #[derive(IntoResponses)]
    #[response(status = 409)]
    pub struct Conflict(pub ApiError);

    #[derive(IntoResponses)]
    #[response(status = 412)]
    pub struct PreconditionFailed(pub ApiError);

    #[derive(IntoResponses)]
    #[response(status = 413)]
    pub struct PayloadTooLarge(pub ApiError);

    /// `content_mismatch`: the content does not have the expected content hash.
    #[derive(IntoResponses)]
    #[response(status = 422)]
    pub struct UnprocessableContent(pub ApiError);

    /// Busy or a dependency is down; includes `Retry-After`.
    #[derive(IntoResponses)]
    #[response(status = 503)]
    pub struct Unavailable(pub ApiError);

    /// `Unavailable`, and when the request waited too long to start it says so: it did
    /// nothing, and the client sends it again after `Retry-After`.
    #[derive(IntoResponses)]
    #[response(status = 503, headers(("x-mindmount-not-started" = String, description = "true: the request did not start and may be sent again")))]
    pub struct UnavailableNotStarted(pub ApiError);
}

/// Response bodies documented as one of several shapes, for the document only.
pub mod bodies {
    use mindmount_proto::types::{EntryMeta, WrittenWithManifest};
    use utoipa::ToSchema;

    /// A write's answer: its entry, or with `?manifest` its entry and the written file's
    /// manifest.
    #[derive(ToSchema)]
    #[serde(untagged)]
    #[allow(dead_code)] // describes a body in the document; never built
    pub enum WrittenBody {
        Entry(EntryMeta),
        WithManifest(WrittenWithManifest),
    }
}

/// Parameters many operations share, defined once. A handler lists them in `params(..)`
/// next to its own tuples, e.g. `params(FilePath, ContextHeader)`.
pub mod params {
    use utoipa::IntoParams;

    #[derive(IntoParams)]
    #[into_params(parameter_in = Header)]
    pub struct ContextHeader {
        /// JSON audit context recorded with the change
        #[param(rename = "x-mindmount-context")]
        pub context: Option<String>,
    }

    #[derive(IntoParams)]
    #[into_params(parameter_in = Header)]
    pub struct IdempotencyHeader {
        /// UUID naming this operation; a retry with the same key gets the first attempt's result
        #[param(rename = "idempotency-key")]
        pub key: Option<String>,
    }

    #[derive(IntoParams)]
    #[into_params(parameter_in = Path)]
    pub struct FilePath {
        /// File path without the leading slash, percent-encoded per segment
        pub path: String,
    }

    #[derive(IntoParams)]
    #[into_params(parameter_in = Query)]
    pub struct QueryPath {
        /// Absolute path
        pub path: String,
    }
}

pub async fn openapi_json() -> axum::Json<utoipa::openapi::OpenApi> {
    axum::Json(ApiDoc::openapi())
}
