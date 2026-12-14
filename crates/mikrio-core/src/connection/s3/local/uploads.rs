//! Inbound multipart bytes stay protected until abort or delivery acceptance.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::io::AsyncRead;

use super::super::delivery::acceptance::{Source, part_bytes};
use super::super::stream::{Blocks, Reader, abandon};
use super::super::{DELIVERY_MAX_BYTES, Error, Operation, S3Connection, Written};
use crate::connection::objects::acquire;
use crate::integrity::{
    ChecksumAlgorithm, ExpectedDigests, ObjectChecksum, PayloadVerifier, PutIntegrity,
};
use crate::metadata::cache::{delivery::Submission, local::LocalCompletion};
use crate::multipart::{CompleteRequest, PartNumber, UploadRequest};
use crate::object::ByteLength;
use crate::{BlobId, OperationError, OperationFailure};

pub(in crate::connection::s3) struct Assembly {
    path: PathBuf,
    parts: std::vec::IntoIter<BlobId>,
    reader: Option<Reader>,
}

impl Assembly {
    // At most one part's guard and digest layout are held at a time.
    // Publication checks the upload revision again after the last byte.
    pub(in crate::connection::s3) async fn read(
        &mut self,
        operation: &Arc<Operation>,
        buffer: &mut [u8],
    ) -> Result<usize, OperationError> {
        loop {
            if let Some(reader) = self.reader.take()
                && reader.remaining() != 0
            {
                let (reader, count) = reader.copy_into(buffer).await?;
                self.reader = Some(reader);
                return Ok(count);
            }

            let Some(id) = self.parts.next() else {
                return Ok(0);
            };

            let guard = acquire(Arc::clone(operation), self.path.clone(), id).await?;
            let payload = operation.cache(move |db| db.local_part_payload(id)).await?;

            self.reader = Some(
                Reader::snapshot(Arc::clone(operation), self.path.clone(), guard, payload, 0)
                    .await?,
            );
        }
    }
}

impl S3Connection {
    pub(in crate::connection::s3) async fn local_part(
        &self,
        request: UploadRequest<String>,
        part: PartNumber,
        length: Option<ByteLength>,
        integrity: PutIntegrity,
        body: impl AsyncRead + Send + 'static,
        terminal: impl FnOnce() -> std::io::Result<ExpectedDigests> + Send + 'static,
    ) -> Result<Written, Error> {
        let length = length.ok_or(Error::Unsupported)?;
        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();
        let _slot = operation.stream_slot().await?;
        let target = request.clone();
        let checksum = operation.cache(move |db| db.local_upload(&target)).await?;

        let verifier = checksum
            .verifier(
                Some(length),
                integrity.fields().checksum_algorithm,
                integrity.expected(),
            )
            .map_err(OperationError::from)?;

        let target = request.clone();

        let output = self
            .reserve_output(&operation, move |db, id, free| {
                db.reserve_local_part(&target, length.get(), id, free)
            })
            .await?
            .ok_or_else(|| OperationError::new(OperationFailure::StoreCorrupt))?;

        let id = output.blob_id;
        let mut blocks = Blocks::default();

        let result = async {
            let (guard, facts) = output
                .publish_part(body, verifier, terminal, |chunk| blocks.update(chunk))
                .await?;

            let result = Written::local(facts.etag(), ObjectChecksum::full(facts.checksum()));
            let digests = blocks.finish();

            operation
                .commit_cache(move |db| {
                    let _guard = guard;
                    db.publish_local_part(&request, part, id, &facts, &digests)
                })
                .await?;

            Ok(result)
        }
        .await;

        if result.is_err() {
            abandon(&operation, id).await;
        } else {
            operation.state.context.wake_maintenance.notify_one();
        }

        result
    }

    pub(in crate::connection::s3) async fn complete_local(
        &self,
        request: CompleteRequest<String>,
    ) -> Result<Written, Error> {
        if request.conditions.if_match().is_some() || request.conditions.if_none_match().is_some() {
            return Err(Error::Unsupported);
        }

        let key = request.upload.key.as_str().to_owned();
        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();
        let _slot = operation.stream_slot().await?;
        let selection = operation
            .cache(move |db| db.select_local_completion(&request))
            .await?;

        let (input, parts, algorithm) = match selection {
            LocalCompletion::Replay(receipt) => {
                return Ok(self.verify_replay(&operation, receipt).await?.written());
            }
            LocalCompletion::Assemble {
                completion,
                representation,
                parts,
                length,
                algorithm,
            } => {
                let input = Submission {
                    delivery_id: format!("mikrio-complete-{}", completion.upload_id),
                    key,
                    length,
                    representation,
                    part_bytes: part_bytes(length),
                    completion: Some(completion),
                };

                (input, parts, algorithm)
            }
        };

        let verifier = PayloadVerifier::with_transport(
            Some(input.length),
            DELIVERY_MAX_BYTES,
            ChecksumAlgorithm::Sha256,
            ExpectedDigests::default(),
            Some(algorithm),
        )
        .map_err(OperationError::from)?;

        let source = Source::Parts(Assembly {
            path: self.local.info.directory.clone(),
            parts: parts.into_iter(),
            reader: None,
        });

        let receipt = self
            .accept(&operation, Arc::new(input), verifier, source, || {
                Ok(ExpectedDigests::default())
            })
            .await?;

        operation.state.context.wake_maintenance.notify_one();
        Ok(receipt.written())
    }
}
