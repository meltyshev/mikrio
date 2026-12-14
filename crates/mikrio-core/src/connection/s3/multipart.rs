//! Local upload IDs never enter the origin upload namespace.

use std::sync::Arc;

use tokio::io::AsyncRead;

use super::write::Upload;
use super::{Error, S3Connection, WriteMode, Written, delivery};
use crate::diagnostics::Work;
use crate::integrity::{ChecksumAlgorithm, ChecksumType, ExpectedDigests, PutIntegrity};
use crate::multipart::{
    CompleteRequest, CreateRequest, CreatedUpload, ListPartsRequest, ListUploadsRequest,
    ListedPart, MultipartChecksum, PartNumber, UploadMarker, UploadRequest,
};
use crate::object::ByteLength;
use crate::{EpochMillis, OperationError, OperationFailure};

pub struct PartPage {
    pub parts: Vec<ListedPart>,
    pub next_part_number_marker: Option<u32>,
    pub checksum: MultipartChecksum,
    pub initiator: Option<String>,
    pub owner: Option<String>,
    pub storage_class: Option<String>,
}

pub struct UploadSummary {
    pub key: String,
    pub upload_id: String,
    pub initiated: EpochMillis,
    pub checksum_algorithm: Option<ChecksumAlgorithm>,
    pub checksum_type: Option<ChecksumType>,
    pub initiator: Option<String>,
    pub owner: Option<String>,
    pub storage_class: Option<String>,
}

pub struct UploadPage {
    pub uploads: Vec<UploadSummary>,
    pub common_prefixes: Vec<String>,
    pub next_marker: Option<UploadMarker>,
}

/// Validate an opaque origin upload ID without interpreting its encoding.
///
/// # Errors
/// Rejects empty IDs, control characters and IDs larger than 1024 bytes.
pub fn validate_upload_id(value: &str) -> Result<(), OperationError> {
    if value.is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
        return Err(OperationError::new(OperationFailure::InvalidArgument));
    }

    Ok(())
}

impl S3Connection {
    fn check_upload(&self, upload: &UploadRequest<String>) -> Result<(), Error> {
        self.check_scope(upload.bucket.as_str(), upload.expected_owner.as_deref())?;
        validate_upload_id(&upload.upload_id)?;

        if self.write_mode == WriteMode::WriteThrough {
            self.require_online()?;

            if upload.upload_id.starts_with("mikrio-u1-") {
                return Err(Error::Unsupported);
            }
        }

        Ok(())
    }

    /// # Errors
    /// Reports scope, unsupported options and initiation failures.
    pub async fn create_multipart_upload(
        &self,
        request: CreateRequest,
    ) -> Result<CreatedUpload<String>, Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;

        if request.tags.is_some() {
            return Err(Error::Unsupported);
        }

        if self.write_mode == WriteMode::WriteBack {
            delivery::validate_metadata(&request.metadata)?;

            let representation =
                delivery::encode_fields(&request.representation, &request.metadata)?;

            let operation = Arc::new(self.local.admit()?);
            let _cancellation = operation.cancel_on_drop();

            return operation
                .commit_cache(move |db| {
                    db.create_local_upload(request.key.as_str(), &representation, request.checksum)
                })
                .await
                .map_err(Error::from);
        }

        self.mutate(
            Work::CreateMultipartUpload,
            None,
            move |origin, attempt| async move { origin.create(request, attempt).await },
        )
        .await
    }

    /// # Errors
    /// Reports identity, length, checksum and remote failures.
    pub async fn upload_part(
        &self,
        request: UploadRequest<String>,
        part: PartNumber,
        length: Option<ByteLength>,
        integrity: PutIntegrity,
        body: impl AsyncRead + Send + 'static,
        terminal: impl FnOnce() -> std::io::Result<ExpectedDigests> + Send + 'static,
    ) -> Result<Written, Error> {
        self.check_upload(&request)?;

        if self.write_mode == WriteMode::WriteBack {
            return Box::pin(self.local_part(request, part, length, integrity, body, terminal))
                .await;
        }

        let upload = Upload::new(body, length, &integrity, terminal)?;

        self.mutate(Work::UploadPart, None, move |origin, attempt| async move {
            origin.part(request, part, integrity, upload, attempt).await
        })
        .await
    }

    /// # Errors
    /// Preserves origin rejections, including embedded errors on HTTP 200.
    pub async fn complete_multipart_upload(
        &self,
        request: CompleteRequest<String>,
    ) -> Result<Written, Error> {
        self.check_upload(&request.upload)?;

        if self.write_mode == WriteMode::WriteBack {
            return Box::pin(self.complete_local(request)).await;
        }

        let key = request.upload.key.as_str().to_owned();

        self.mutate(
            Work::CompleteMultipartUpload,
            Some(key),
            move |origin, attempt| async move { origin.complete(request, attempt).await },
        )
        .await
    }

    /// # Errors
    /// Reports scope, identity and origin failures.
    pub async fn abort_multipart_upload(
        &self,
        request: UploadRequest<String>,
    ) -> Result<(), Error> {
        self.check_upload(&request)?;

        if self.write_mode == WriteMode::WriteBack {
            let operation = Arc::new(self.local.admit()?);
            let _cancellation = operation.cancel_on_drop();

            operation
                .commit_cache(move |db| db.abort_local_upload(&request))
                .await?;

            operation.state.context.wake_maintenance.notify_one();
            return Ok(());
        }

        self.mutate(
            Work::AbortMultipartUpload,
            None,
            move |origin, attempt| async move { origin.abort(request, attempt).await },
        )
        .await
    }

    /// # Errors
    /// Reports scope, identity and origin failures.
    pub async fn list_parts(&self, request: ListPartsRequest<String>) -> Result<PartPage, Error> {
        self.check_upload(&request.upload)?;

        if self.write_mode == WriteMode::WriteBack {
            let operation = Arc::new(self.local.admit()?);

            return operation
                .cache(move |db| db.local_parts(&request))
                .await
                .map_err(Error::from);
        }

        self.local
            .admit()?
            .interrupted(self.origin.parts(request))
            .await?
    }

    /// # Errors
    /// Reports scope, pagination and origin failures.
    pub async fn list_multipart_uploads(
        &self,
        request: ListUploadsRequest,
    ) -> Result<UploadPage, Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;

        if self.write_mode == WriteMode::WriteBack {
            let operation = Arc::new(self.local.admit()?);

            return operation
                .cache(move |db| db.local_uploads(&request))
                .await
                .map_err(Error::from);
        }

        self.require_online()?;

        self.local
            .admit()?
            .interrupted(self.origin.uploads(request))
            .await?
    }
}
