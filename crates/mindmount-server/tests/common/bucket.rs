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
