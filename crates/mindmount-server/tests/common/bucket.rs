//! What is in the S3 bucket, listed directly: the server itself never lists it.

use std::collections::BTreeSet;

use futures::TryStreamExt;
use object_store::ObjectStore;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use uuid::Uuid;

use super::{TestApp, env};

/// The keys of every chunk object of the app's tenant, however new.
pub async fn objects(app: &TestApp) -> BTreeSet<String> {
    let tenant = app.tenant_id().await;
    let prefix = format!("{}/tenants/{tenant}/chunks", app.state.config.blobs.prefix);
    let store = AmazonS3Builder::from_env()
        .with_bucket_name(&env().bucket)
        .with_endpoint(&env().s3_endpoint)
        .with_allow_http(true)
        .with_virtual_hosted_style_request(false)
        .build()
        .expect("an S3 client for the test bucket");
    store
        .list(Some(&Path::from(prefix)))
        .map_ok(|meta| meta.location.to_string())
        .try_collect()
        .await
        .expect("listing the test bucket")
}

/// The ids of every chunk object of the app's tenant.
pub async fn object_ids(app: &TestApp) -> BTreeSet<Uuid> {
    objects(app)
        .await
        .iter()
        .map(|key| {
            let (_, id) = key.rsplit_once('/').expect("a chunk key has a folder");
            Uuid::parse_str(id).expect("a chunk key ends with its id")
        })
        .collect()
}

/// The chunk ids of the app's tenant that `sql` selects, as the table owner. `$1` is the
/// tenant; each row is one id.
async fn ids(app: &TestApp, sql: &'static str) -> BTreeSet<Uuid> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar(sql)
        .bind(tenant)
        .fetch_all(app.owner_pool().await)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

/// Every chunk id a node or a version of the app's tenant holds.
pub async fn manifest_ids(app: &TestApp) -> BTreeSet<Uuid> {
    let nodes = ids(
        app,
        "SELECT unnest(chunk_ids) FROM nodes WHERE tenant_id = $1",
    )
    .await;
    let versions = ids(
        app,
        "SELECT unnest(chunk_ids) FROM versions WHERE tenant_id = $1",
    )
    .await;
    nodes.union(&versions).copied().collect()
}

/// The chunk ids in the delete queue.
pub async fn queued_ids(app: &TestApp) -> BTreeSet<Uuid> {
    ids(
        app,
        "SELECT chunk_id FROM object_deletes WHERE tenant_id = $1",
    )
    .await
}

/// The chunk ids of pending uploads.
pub async fn pending_ids(app: &TestApp) -> BTreeSet<Uuid> {
    ids(
        app,
        "SELECT chunk_id FROM object_uploads WHERE tenant_id = $1",
    )
    .await
}

/// Every manifest id has an object: nothing a file or a version holds was deleted.
pub async fn assert_every_manifest_id_has_an_object(app: &TestApp) {
    let objects = object_ids(app).await;
    let missing: Vec<Uuid> = manifest_ids(app)
        .await
        .difference(&objects)
        .copied()
        .collect();
    assert!(
        missing.is_empty(),
        "files or versions whose chunks are gone: {missing:?}"
    );
}

/// Every chunk is accounted for: each object is held by a node or a version, pending, or
/// queued (an id still held may be queued too: the delete worker checks it), and every id a
/// node or a version holds has its object and is not pending.
pub async fn assert_every_chunk_accounted_for(app: &TestApp) {
    assert_every_manifest_id_has_an_object(app).await;
    let objects = object_ids(app).await;
    let held = manifest_ids(app).await;
    let pending = pending_ids(app).await;
    let queued = queued_ids(app).await;
    let held_and_pending: Vec<&Uuid> = held.intersection(&pending).collect();
    assert!(
        held_and_pending.is_empty(),
        "chunks both held and pending: {held_and_pending:?}"
    );
    let unowned: Vec<&Uuid> = objects
        .iter()
        .filter(|id| !held.contains(id) && !pending.contains(id) && !queued.contains(id))
        .collect();
    assert!(
        unowned.is_empty(),
        "chunks nothing accounts for: {unowned:?}"
    );
}
