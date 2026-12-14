use std::sync::{Arc, OnceLock};

use aws_sdk_s3::types::ChecksumAlgorithm;

use super::{Attempt, Error, Origin, date, service_error, upload_config};
use crate::integrity::ChecksumType;
use crate::object::PutRequest;
use crate::s3::write::{Deleted, Upload, Written};
use crate::{OperationError, OperationFailure};

impl Origin {
    pub(in crate::connection::s3) async fn put(
        &self,
        request: PutRequest,
        upload: Upload,
        attempt: Attempt,
    ) -> Result<Written, Error> {
        let fields = request.representation.fields();
        let integrity = request.integrity.fields();
        let failure = Arc::new(OnceLock::new());
        let body = upload.stream(Arc::clone(&failure)).await?;
        let config = upload_config(&body);

        let output = self
            .client()
            .await
            .put_object()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.key.as_str())
            .set_if_match(request.conditions.if_match().map(str::to_owned))
            .set_if_none_match(request.conditions.if_none_match().map(str::to_owned))
            .set_content_type(fields.content_type.clone())
            .set_content_language(fields.content_language.clone())
            .set_content_encoding(fields.content_encoding.clone())
            .set_content_disposition(fields.content_disposition.clone())
            .set_cache_control(fields.cache_control.clone())
            .set_expires(fields.expires.map(date))
            .set_metadata(Some(request.metadata.into_entries().into_iter().collect()))
            .set_content_md5(integrity.content_md5.clone())
            .set_checksum_algorithm(
                integrity
                    .checksum_algorithm
                    .map(|algorithm| ChecksumAlgorithm::from(algorithm.as_str())),
            )
            .set_checksum_crc32(integrity.checksum_crc32.clone())
            .set_checksum_crc32_c(integrity.checksum_crc32c.clone())
            .set_checksum_crc64_nvme(integrity.checksum_crc64_nvme.clone())
            .set_checksum_sha1(integrity.checksum_sha1.clone())
            .set_checksum_sha256(integrity.checksum_sha256.clone())
            .body(body)
            .customize()
            .config_override(config)
            .interceptor(attempt)
            .send()
            .await
            .map_err(|error| upload_error(&failure, &error))?;

        Ok(Written {
            delivery: None,
            etag: output.e_tag.ok_or(Error::InvalidResponse)?,
            version_id: output.version_id,
            checksum_type: checksum_type(output.checksum_type.as_ref())?,
            checksum_crc32: output.checksum_crc32,
            checksum_crc32c: output.checksum_crc32_c,
            checksum_crc64_nvme: output.checksum_crc64_nvme,
            checksum_sha1: output.checksum_sha1,
            checksum_sha256: output.checksum_sha256,
        })
    }

    pub(in crate::connection::s3) async fn delete(
        &self,
        key: String,
        condition: Option<String>,
        attempt: Attempt,
    ) -> Result<Deleted, Error> {
        let output = self
            .client()
            .await
            .delete_object()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(key)
            .set_if_match(condition)
            .customize()
            .interceptor(attempt)
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        Ok(Deleted {
            version_id: output.version_id,
            delete_marker: output.delete_marker,
        })
    }
}

pub(super) fn upload_error<E: super::ProvideErrorMetadata>(
    failure: &OnceLock<OperationFailure>,
    error: &super::SdkError<E>,
) -> Error {
    match failure.get() {
        Some(failure) => Error::Local(OperationError::new(*failure).uncommitted()),
        None => service_error(error),
    }
}

pub(super) fn checksum_type(
    value: Option<&aws_sdk_s3::types::ChecksumType>,
) -> Result<Option<ChecksumType>, Error> {
    match value.map(aws_sdk_s3::types::ChecksumType::as_str) {
        Some("FULL_OBJECT") => Ok(Some(ChecksumType::FullObject)),
        Some("COMPOSITE") => Ok(Some(ChecksumType::Composite)),
        None => Ok(None),
        _ => Err(Error::InvalidResponse),
    }
}
