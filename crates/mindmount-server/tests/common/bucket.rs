//! What is in the S3 bucket, listed directly: the server itself never lists it.

use std::collections::BTreeSet;

use futures::TryStreamExt;
use object_store::ObjectStore;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;

use super::{TestApp, env};

/// The keys of every object under the app's tenant prefix, however new.
pub async fn objects(app: &TestApp) -> BTreeSet<String> {
    let tenant = app.tenant_id().await;
    let prefix = format!("{}/tenants/{tenant}/blobs", app.state.config.blobs.prefix);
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

/// The keys of the app's tenant that `sql` selects, as the table owner. `$1` is the tenant.
async fn keys(app: &TestApp, sql: &'static str) -> BTreeSet<String> {
    let tenant = app.tenant_id().await;
    sqlx::query_scalar(sql)
        .bind(tenant)
        .fetch_all(app.owner_pool().await)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

/// Every object has exactly one owner: under the tenant's prefix, each object is referenced
/// by a node or a version, or is one pending upload (`object_uploads`), or is one queued
/// delete (`object_deletes`), and no key is in two of those groups, in the bucket or not.
/// Every key a node or a version references is in the bucket, and neither pending nor queued.
pub async fn assert_every_object_has_one_owner(app: &TestApp) {
    let objects = objects(app).await;
    let node_keys = keys(
        app,
        "SELECT object_key FROM nodes WHERE tenant_id = $1 AND object_key IS NOT NULL",
    )
    .await;
    let version_keys = keys(
        app,
        "SELECT object_key FROM versions WHERE tenant_id = $1 AND object_key IS NOT NULL",
    )
    .await;
    let referenced: BTreeSet<String> = node_keys.union(&version_keys).cloned().collect();
    let pending = keys(
        app,
        "SELECT object_key FROM object_uploads WHERE tenant_id = $1",
    )
    .await;
    let queued = keys(
        app,
        "SELECT object_key FROM object_deletes WHERE tenant_id = $1",
    )
    .await;

    let groups = [
        ("referenced", &referenced),
        ("pending", &pending),
        ("queued", &queued),
    ];
    for (index, (name, group)) in groups.iter().enumerate() {
        for (other_name, other) in &groups[index + 1..] {
            let both: Vec<&String> = group.intersection(other).collect();
            assert!(
                both.is_empty(),
                "keys both {name} and {other_name}: {both:?}"
            );
        }
    }
    let unowned: Vec<&String> = objects
        .iter()
        .filter(|key| groups.iter().all(|(_, group)| !group.contains(*key)))
        .collect();
    assert!(unowned.is_empty(), "objects nothing owns: {unowned:?}");
    let missing: Vec<&String> = referenced.difference(&objects).collect();
    assert!(
        missing.is_empty(),
        "files or versions whose object is gone: {missing:?}"
    );
}
