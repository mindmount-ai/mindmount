use anyhow::Context;
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::types::{
    AbortIncompleteMultipartUpload, BucketLifecycleConfiguration, ExpirationStatus, LifecycleRule,
    LifecycleRuleFilter,
};
use mindmount_server::config::BlobConfig;

const RULE_ID: &str = "mindmount-abort-incomplete-uploads";
const ABORT_AFTER_DAYS: i32 = 1;
const NO_LIFECYCLE_CONFIGURATION: &str = "NoSuchLifecycleConfiguration";

/// Only S3's explicit "no configuration" answer means there are no rules to keep. Any
/// other failure (access denied, throttling, a network error) must stop the install: the
/// PUT below replaces every rule on the bucket.
fn is_missing_configuration(code: Option<&str>) -> bool {
    code == Some(NO_LIFECYCLE_CONFIGURATION)
}

/// Installs (or replaces) the "abort incomplete multipart uploads" rule on the blob prefix,
/// keeping every other rule on the bucket.
pub async fn ensure_abort_incomplete_rule(blobs: &BlobConfig) -> anyhow::Result<()> {
    let shared = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let mut s3_config = aws_sdk_s3::config::Builder::from(&shared)
        .region(aws_sdk_s3::config::Region::new(blobs.region.clone()))
        .force_path_style(blobs.force_path_style);
    if let Some(endpoint) = blobs.endpoint_str() {
        s3_config = s3_config.endpoint_url(endpoint);
    }
    let client = aws_sdk_s3::Client::from_conf(s3_config.build());

    let existing = match client
        .get_bucket_lifecycle_configuration()
        .bucket(&blobs.bucket)
        .send()
        .await
    {
        Ok(output) => output.rules.unwrap_or_default(),
        Err(error) if is_missing_configuration(error.code()) => Vec::new(),
        Err(error) => {
            return Err(anyhow::Error::new(error).context("reading the bucket's lifecycle rules"));
        }
    };
    let mut rules: Vec<LifecycleRule> = existing
        .into_iter()
        .filter(|rule| rule.id.as_deref() != Some(RULE_ID))
        .collect();
    rules.push(
        LifecycleRule::builder()
            .id(RULE_ID)
            .status(ExpirationStatus::Enabled)
            .filter(
                LifecycleRuleFilter::builder()
                    .prefix(format!("{}/", blobs.prefix))
                    .build(),
            )
            .abort_incomplete_multipart_upload(
                AbortIncompleteMultipartUpload::builder()
                    .days_after_initiation(ABORT_AFTER_DAYS)
                    .build(),
            )
            .build()
            .context("building the lifecycle rule")?,
    );
    client
        .put_bucket_lifecycle_configuration()
        .bucket(&blobs.bucket)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .set_rules(Some(rules))
                .build()
                .context("building the lifecycle configuration")?,
        )
        .send()
        .await
        .context("putting the bucket's lifecycle rules")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_missing_configuration;

    #[test]
    fn only_a_missing_configuration_counts_as_no_rules() {
        assert!(is_missing_configuration(Some(
            "NoSuchLifecycleConfiguration"
        )));
        assert!(!is_missing_configuration(Some("AccessDenied")));
        assert!(!is_missing_configuration(Some("SlowDown")));
        assert!(
            !is_missing_configuration(None),
            "a network error has no service code"
        );
    }
}
