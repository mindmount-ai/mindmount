//! A multipart upload of uploaded and copied parts through the AWS SDK (`object_store` has no
//! part copy): `CreateMultipartUpload`, `UploadPart`, `UploadPartCopy`,
//! `CompleteMultipartUpload`, `AbortMultipartUpload`.

use async_trait::async_trait;
use aws_sdk_s3::Client;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use tokio::task::JoinSet;

use super::s3::STORE_NAME;
use super::{BlobError, BlobKey, ByteRange, ComposedUpload};
use crate::error::error_chain;

/// S3's error code for a key that does not exist, the copy source of a part copy included.
const NO_SUCH_KEY: &str = "NoSuchKey";

/// Parts run as tasks, so they progress while the caller reads the base or the delta body.
pub(super) struct S3ComposedUpload {
    client: Client,
    bucket: String,
    key: String,
    upload_id: String,
    parts_in_flight: usize,
    running: JoinSet<Result<CompletedPart, BlobError>>,
    done: Vec<CompletedPart>,
}

impl S3ComposedUpload {
    pub(super) async fn start(
        client: Client,
        bucket: String,
        key: &BlobKey,
        parts_in_flight: usize,
    ) -> Result<Self, BlobError> {
        let created = client
            .create_multipart_upload()
            .bucket(&bucket)
            .key(key.as_str())
            .send()
            .await
            .map_err(sdk_error)?;
        let upload_id = created
            .upload_id()
            .ok_or_else(|| storage_error("CreateMultipartUpload answered without an upload id"))?
            .to_owned();
        Ok(Self {
            client,
            bucket,
            key: key.as_str().to_owned(),
            upload_id,
            parts_in_flight: parts_in_flight.max(1),
            running: JoinSet::new(),
            done: Vec::new(),
        })
    }

    /// Waits until fewer than `parts_in_flight` parts run.
    async fn wait_for_slot(&mut self) -> Result<(), BlobError> {
        while self.running.len() >= self.parts_in_flight {
            self.settle_one().await?;
        }
        Ok(())
    }

    async fn settle_all(&mut self) -> Result<(), BlobError> {
        while !self.running.is_empty() {
            self.settle_one().await?;
        }
        Ok(())
    }

    async fn settle_one(&mut self) -> Result<(), BlobError> {
        match self.running.join_next().await {
            None => Ok(()),
            Some(Ok(part)) => {
                self.done.push(part?);
                Ok(())
            }
            Some(Err(failed)) => Err(storage_error(format!("a part task failed: {failed}"))),
        }
    }
}

#[async_trait]
impl ComposedUpload for S3ComposedUpload {
    async fn upload_part(&mut self, number: u16, bytes: Bytes) -> Result<(), BlobError> {
        self.wait_for_slot().await?;
        let request = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .part_number(i32::from(number))
            .body(bytes.into());
        self.running.spawn(async move {
            let sent = request.send().await.map_err(sdk_error)?;
            completed(number, sent.e_tag())
        });
        Ok(())
    }

    /// Keys are made of unreserved characters only (`BlobKey::for_new_blob` under a
    /// canonical prefix), so the copy source needs no percent-encoding.
    async fn copy_part(
        &mut self,
        number: u16,
        source: &BlobKey,
        range: ByteRange,
    ) -> Result<(), BlobError> {
        self.wait_for_slot().await?;
        let request = self
            .client
            .upload_part_copy()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .part_number(i32::from(number))
            .copy_source(format!("{}/{}", self.bucket, source.as_str()))
            .copy_source_range(copy_source_range(range));
        self.running.spawn(async move {
            let copied = request.send().await.map_err(sdk_error)?;
            completed(
                number,
                copied.copy_part_result().and_then(|result| result.e_tag()),
            )
        });
        Ok(())
    }

    async fn complete(mut self: Box<Self>) -> Result<(), BlobError> {
        if let Err(failed) = self.settle_all().await {
            if let Err(abort) = ComposedUpload::abort(self).await {
                tracing::warn!(error = %error_chain(&abort), "multipart abort failed; the bucket's abort-incomplete-uploads rule will reap it");
            }
            return Err(failed);
        }
        let mut parts = std::mem::take(&mut self.done);
        parts.sort_by_key(|part| part.part_number());
        self.client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            )
            .send()
            .await
            .map_err(sdk_error)?;
        Ok(())
    }

    async fn abort(mut self: Box<Self>) -> Result<(), BlobError> {
        self.running.shutdown().await;
        self.client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .send()
            .await
            .map_err(sdk_error)?;
        Ok(())
    }
}

/// Always the closed form `bytes=first-last`: some S3-compatible stores accept suffix and
/// open ranges that AWS refuses, and a test passing with one would hide a failure on AWS.
fn copy_source_range(range: ByteRange) -> String {
    format!("bytes={}-{}", range.start, range.end_exclusive - 1)
}

fn completed(number: u16, e_tag: Option<&str>) -> Result<CompletedPart, BlobError> {
    let e_tag = e_tag.ok_or_else(|| storage_error("a part answered without an ETag"))?;
    Ok(CompletedPart::builder()
        .part_number(i32::from(number))
        .e_tag(e_tag)
        .build())
}

fn sdk_error<E, R>(error: SdkError<E, R>) -> BlobError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    if error.code() == Some(NO_SUCH_KEY) {
        return BlobError::NotFound;
    }
    BlobError::Storage(object_store::Error::Generic {
        store: STORE_NAME,
        source: Box::new(error),
    })
}

fn storage_error(message: impl Into<String>) -> BlobError {
    BlobError::Storage(object_store::Error::Generic {
        store: STORE_NAME,
        source: message.into().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_source_range_is_closed_and_inclusive() {
        let range = ByteRange {
            start: 5,
            end_exclusive: 16,
        };
        assert_eq!(copy_source_range(range), "bytes=5-15");
    }
}
