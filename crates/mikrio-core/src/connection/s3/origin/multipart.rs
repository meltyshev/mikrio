use std::sync::{Arc, OnceLock};

use aws_sdk_s3::config::RequestChecksumCalculation;
use aws_sdk_s3::types::{self, CompletedMultipartUpload, CompletedPart, EncodingType};

use super::write::{checksum_type, upload_error};
use super::{Attempt, Error, Origin, date, decode, service_error, timestamp, upload_config};
use crate::integrity::{Checksum, ChecksumAlgorithm, ChecksumType, PutIntegrity};
use crate::multipart::{
    CompleteRequest, CreateRequest, CreatedUpload, ListPartsRequest, ListUploadsRequest,
    ListedPart, MultipartChecksum, PartNumber, UploadMarker, UploadRequest,
};
use crate::object::ByteLength;
use crate::s3::write::Upload;
use crate::s3::{PartPage, UploadPage, UploadSummary, Written, validate_upload_id};

fn wire_type(value: ChecksumType) -> types::ChecksumType {
    match value {
        ChecksumType::FullObject => types::ChecksumType::FullObject,
        ChecksumType::Composite => types::ChecksumType::Composite,
    }
}

fn checksum_algorithm(
    value: Option<&types::ChecksumAlgorithm>,
) -> Result<Option<ChecksumAlgorithm>, Error> {
    value
        .map(|value| ChecksumAlgorithm::parse(value.as_str()))
        .transpose()
        .map_err(|_| Error::InvalidResponse)
}

fn selection(
    algorithm: Option<&types::ChecksumAlgorithm>,
    mode: Option<&types::ChecksumType>,
) -> Result<MultipartChecksum, Error> {
    MultipartChecksum::new(
        checksum_algorithm(algorithm)?.ok_or(Error::InvalidResponse)?,
        checksum_type(mode)?.ok_or(Error::InvalidResponse)?,
    )
    .map_err(|_| Error::InvalidResponse)
}

fn upload_id(value: Option<String>) -> Result<String, Error> {
    value
        .filter(|id| validate_upload_id(id).is_ok())
        .ok_or(Error::InvalidResponse)
}

fn number(value: u32) -> Result<i32, Error> {
    i32::try_from(value).map_err(|_| Error::Unsupported)
}

impl Origin {
    pub(in crate::connection::s3) async fn create(
        &self,
        request: CreateRequest,
        attempt: Attempt,
    ) -> Result<CreatedUpload<String>, Error> {
        let fields = request.representation.fields();

        let output = self
            .client()
            .await
            .create_multipart_upload()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.key.as_str())
            .set_content_type(fields.content_type.clone())
            .set_content_language(fields.content_language.clone())
            .set_content_encoding(fields.content_encoding.clone())
            .set_content_disposition(fields.content_disposition.clone())
            .set_cache_control(fields.cache_control.clone())
            .set_expires(fields.expires.map(date))
            .set_metadata(Some(request.metadata.into_entries().into_iter().collect()))
            .checksum_algorithm(types::ChecksumAlgorithm::from(
                request.checksum.algorithm().as_str(),
            ))
            .checksum_type(wire_type(request.checksum.checksum_type()))
            .customize()
            .interceptor(attempt)
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        Ok(CreatedUpload {
            upload_id: upload_id(output.upload_id)?,
            checksum: selection(
                output.checksum_algorithm.as_ref(),
                output.checksum_type.as_ref(),
            )?,
        })
    }

    pub(in crate::connection::s3) async fn part(
        &self,
        request: UploadRequest<String>,
        part: PartNumber,
        integrity: PutIntegrity,
        upload: Upload,
        attempt: Attempt,
    ) -> Result<Written, Error> {
        let integrity = integrity.fields();
        let failure = Arc::new(OnceLock::new());
        let body = upload.stream(Arc::clone(&failure)).await?;

        // An omitted part algorithm belongs to the origin upload. Neither
        // the local PUT default nor the SDK default can renegotiate it.
        let config = upload_config(&body)
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired);

        let output = self
            .client()
            .await
            .upload_part()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.key.as_str())
            .upload_id(request.upload_id)
            .part_number(number(part.get())?)
            .set_content_md5(integrity.content_md5.clone())
            .set_checksum_algorithm(
                integrity
                    .checksum_algorithm
                    .map(|algorithm| types::ChecksumAlgorithm::from(algorithm.as_str())),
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
            version_id: None,
            checksum_type: None,
            checksum_crc32: output.checksum_crc32,
            checksum_crc32c: output.checksum_crc32_c,
            checksum_crc64_nvme: output.checksum_crc64_nvme,
            checksum_sha1: output.checksum_sha1,
            checksum_sha256: output.checksum_sha256,
        })
    }

    pub(in crate::connection::s3) async fn complete(
        &self,
        request: CompleteRequest<String>,
        attempt: Attempt,
    ) -> Result<Written, Error> {
        let mut parts = CompletedMultipartUpload::builder();

        for selected in request.parts.parts() {
            let mut part = CompletedPart::builder()
                .part_number(number(selected.part_number.get())?)
                .e_tag(&selected.etag);

            if let Some(checksum) = selected.checksum {
                let value = checksum.encode();

                part = match checksum.algorithm() {
                    ChecksumAlgorithm::Crc32 => part.checksum_crc32(value),
                    ChecksumAlgorithm::Crc32c => part.checksum_crc32_c(value),
                    ChecksumAlgorithm::Crc64Nvme => part.checksum_crc64_nvme(value),
                    ChecksumAlgorithm::Sha1 => part.checksum_sha1(value),
                    ChecksumAlgorithm::Sha256 => part.checksum_sha256(value),
                };
            }

            parts = parts.parts(part.build());
        }

        let mut complete = self
            .client()
            .await
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.upload.key.as_str())
            .upload_id(request.upload.upload_id)
            .multipart_upload(parts.build())
            .set_if_match(request.conditions.if_match().map(str::to_owned))
            .set_if_none_match(request.conditions.if_none_match().map(str::to_owned))
            .set_mpu_object_size(
                request
                    .content_length
                    .map(|length| i64::try_from(length.get()))
                    .transpose()
                    .map_err(|_| Error::Unsupported)?,
            )
            .set_checksum_type(request.checksum_type.map(wire_type));

        if let Some(checksum) = request.checksum {
            let value = checksum.encode();

            complete = match checksum.digest().algorithm() {
                ChecksumAlgorithm::Crc32 => complete.checksum_crc32(value),
                ChecksumAlgorithm::Crc32c => complete.checksum_crc32_c(value),
                ChecksumAlgorithm::Crc64Nvme => complete.checksum_crc64_nvme(value),
                ChecksumAlgorithm::Sha1 => complete.checksum_sha1(value),
                ChecksumAlgorithm::Sha256 => complete.checksum_sha256(value),
            };
        }

        let output = complete
            .customize()
            .interceptor(attempt)
            .send()
            .await
            .map_err(|error| service_error(&error))?;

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

    pub(in crate::connection::s3) async fn abort(
        &self,
        request: UploadRequest<String>,
        attempt: Attempt,
    ) -> Result<(), Error> {
        self.client()
            .await
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.key.as_str())
            .upload_id(request.upload_id)
            .customize()
            .interceptor(attempt)
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        Ok(())
    }

    pub(in crate::connection::s3) async fn parts(
        &self,
        request: ListPartsRequest<String>,
    ) -> Result<PartPage, Error> {
        let output = self
            .client()
            .await
            .list_parts()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.upload.key.as_str())
            .upload_id(request.upload.upload_id)
            .part_number_marker(request.part_number_marker.to_string())
            .max_parts(number(request.max_parts.get())?)
            .customize()
            .interceptor(self.attempt(false))
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        if output.parts().len() > 1000 {
            return Err(Error::InvalidResponse);
        }

        // S3 can return the last part number even on the final page.
        let next_part_number_marker = if output.is_truncated.ok_or(Error::InvalidResponse)? {
            let marker = output
                .next_part_number_marker
                .ok_or(Error::InvalidResponse)?;
            Some(marker.parse().map_err(|_| Error::InvalidResponse)?)
        } else {
            None
        };

        let checksum = selection(
            output.checksum_algorithm.as_ref(),
            output.checksum_type.as_ref(),
        )?;

        let parts = output
            .parts
            .unwrap_or_default()
            .into_iter()
            .map(|part| {
                let value = match checksum.algorithm() {
                    ChecksumAlgorithm::Crc32 => part.checksum_crc32,
                    ChecksumAlgorithm::Crc32c => part.checksum_crc32_c,
                    ChecksumAlgorithm::Crc64Nvme => part.checksum_crc64_nvme,
                    ChecksumAlgorithm::Sha1 => part.checksum_sha1,
                    ChecksumAlgorithm::Sha256 => part.checksum_sha256,
                }
                .ok_or(Error::InvalidResponse)?;

                Ok(ListedPart {
                    part_number: PartNumber::new(
                        u32::try_from(part.part_number.ok_or(Error::InvalidResponse)?)
                            .map_err(|_| Error::InvalidResponse)?,
                    )
                    .map_err(|_| Error::InvalidResponse)?,
                    size: ByteLength::for_put(
                        u64::try_from(part.size.ok_or(Error::InvalidResponse)?)
                            .map_err(|_| Error::InvalidResponse)?,
                    )
                    .map_err(|_| Error::InvalidResponse)?,
                    etag: part.e_tag.ok_or(Error::InvalidResponse)?,
                    last_modified: timestamp(part.last_modified.ok_or(Error::InvalidResponse)?)?,
                    checksum: Checksum::parse(checksum.algorithm(), &value)
                        .map_err(|_| Error::InvalidResponse)?,
                })
            })
            .collect::<Result<_, Error>>()?;

        Ok(PartPage {
            parts,
            checksum,
            next_part_number_marker,
            initiator: output.initiator.and_then(|initiator| initiator.id),
            owner: output.owner.and_then(|owner| owner.id),
            storage_class: output.storage_class.map(|value| value.as_str().to_owned()),
        })
    }

    pub(in crate::connection::s3) async fn uploads(
        &self,
        request: ListUploadsRequest,
    ) -> Result<UploadPage, Error> {
        let output = self
            .client()
            .await
            .list_multipart_uploads()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .encoding_type(EncodingType::Url)
            .set_prefix(request.prefix)
            .set_delimiter(request.delimiter)
            .set_key_marker(request.key_marker)
            .set_upload_id_marker(request.upload_id_marker)
            .max_uploads(number(request.max_uploads.get())?)
            .customize()
            .interceptor(self.attempt(false))
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        if output.encoding_type != Some(EncodingType::Url)
            || output.uploads().len() + output.common_prefixes().len() > 1000
        {
            return Err(Error::InvalidResponse);
        }

        // S3 can include empty or populated markers on the final page.
        let next_marker = if output.is_truncated.ok_or(Error::InvalidResponse)? {
            Some(UploadMarker {
                key: decode(output.next_key_marker().filter(|key| !key.is_empty()))?,
                upload_id: output.next_upload_id_marker.filter(|id| !id.is_empty()),
            })
        } else {
            None
        };

        let uploads = output
            .uploads
            .unwrap_or_default()
            .into_iter()
            .map(|item| {
                let algorithm = checksum_algorithm(item.checksum_algorithm.as_ref())?;
                let mode = checksum_type(item.checksum_type.as_ref())?;

                if let (Some(algorithm), Some(mode)) = (algorithm, mode)
                    && !algorithm.supports_multipart(mode)
                {
                    return Err(Error::InvalidResponse);
                }

                Ok(UploadSummary {
                    key: decode(item.key())?,
                    upload_id: upload_id(item.upload_id)?,
                    initiated: timestamp(item.initiated.ok_or(Error::InvalidResponse)?)?,
                    checksum_algorithm: algorithm,
                    checksum_type: mode,
                    initiator: item.initiator.and_then(|initiator| initiator.id),
                    owner: item.owner.and_then(|owner| owner.id),
                    storage_class: item.storage_class.map(|value| value.as_str().to_owned()),
                })
            })
            .collect::<Result<_, Error>>()?;

        let common_prefixes = output
            .common_prefixes
            .unwrap_or_default()
            .iter()
            .map(|value| decode(value.prefix()))
            .collect::<Result<_, Error>>()?;

        Ok(UploadPage {
            uploads,
            common_prefixes,
            next_marker,
        })
    }
}
