use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::Instant;

use super::super::stream::{Blocks, Reader, abandon, prepare_output};
use super::super::{ADMISSION_TIMEOUT, Traffic};
use super::{
    DELIVERY_MAX_BYTES, Delivery, DeliveryState, Error, Operation, S3Connection, Submission,
    encode_fields, invalid, validate_delivery_id, validate_enqueue,
};
use crate::body::ReadBody;
use crate::connection::maintenance;
use crate::connection::objects::write::Output;
use crate::connection::objects::{CHUNK_BYTES, acquire, native};
use crate::integrity::{
    Checksum, ChecksumAlgorithm, ExpectedDigests, ObjectChecksum, PayloadVerifier,
};
use crate::metadata::cache::Admission;
use crate::metadata::cache::delivery::{Part, Reservation};
use crate::object::{PUT_MAX_BYTES, PutRequest};
use crate::{BlobId, OperationError, OperationFailure};

pub(in crate::connection::s3) fn part_bytes(length: u64) -> u64 {
    if length <= PUT_MAX_BYTES {
        return PUT_MAX_BYTES;
    }

    length.div_ceil(10_000).div_ceil(1 << 20).max(64) << 20
}

pub(in crate::connection::s3) enum Source {
    Stream(std::pin::Pin<Box<dyn AsyncRead + Send>>),
    Parts(super::super::local::Assembly),
}

impl Source {
    async fn read(
        &mut self,
        operation: &Arc<Operation>,
        buffer: &mut [u8],
    ) -> Result<usize, OperationError> {
        match self {
            Self::Stream(body) => body
                .read(buffer)
                .await
                .map_err(|error| OperationError::caused(OperationFailure::BodyReadFailed, error)),
            Self::Parts(parts) => parts.read(operation, buffer).await,
        }
    }
}

impl S3Connection {
    /// Stream a verified immutable body into local custody, without contacting S3.
    ///
    /// # Errors
    /// Requires a unique key, a stable ID, exact length and sufficient capacity.
    pub async fn enqueue_object(
        &self,
        delivery_id: String,
        request: PutRequest,
        body: impl AsyncRead + Send + 'static,
    ) -> Result<Delivery, Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;
        validate_enqueue(&delivery_id, &request)?;

        self.submit(
            delivery_id,
            request,
            body,
            || Ok(ExpectedDigests::default()),
        )
        .await
    }

    pub(in crate::connection::s3) async fn local_put(
        &self,
        request: PutRequest,
        body: impl AsyncRead + Send + 'static,
        terminal: impl FnOnce() -> io::Result<ExpectedDigests> + Send,
    ) -> Result<crate::s3::Written, Error> {
        if request.conditions.if_match().is_some() || request.conditions.if_none_match().is_some() {
            return Err(Error::Unsupported);
        }

        let length = request.content_length.ok_or(Error::Unsupported)?.get();

        if length > PUT_MAX_BYTES {
            return Err(OperationError::new(OperationFailure::EntityTooLarge).into());
        }

        super::validate_submission(&request)?;

        // One PUT per key for the lifetime of the directory. Separate domains
        // keep PUT, multipart and application-supplied IDs disjoint.
        let key = Sha256::digest(request.key.as_str().as_bytes());

        let id = format!(
            "mikrio-put-{}",
            base64_simd::URL_SAFE_NO_PAD.encode_to_string(key)
        );

        Ok(self.submit(id, request, body, terminal).await?.written())
    }

    async fn submit(
        &self,
        delivery_id: String,
        request: PutRequest,
        body: impl AsyncRead + Send + 'static,
        terminal: impl FnOnce() -> io::Result<ExpectedDigests> + Send,
    ) -> Result<Delivery, Error> {
        let length = request.content_length.ok_or_else(invalid)?.get();

        let input = Arc::new(Submission {
            completion: None,
            delivery_id,
            key: request.key.as_str().to_owned(),
            length,
            representation: encode_fields(&request.representation, &request.metadata)?,
            part_bytes: part_bytes(length),
        });

        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();
        let _slot = operation.stream_slot().await?;

        let verifier = PayloadVerifier::with_transport(
            Some(length),
            DELIVERY_MAX_BYTES,
            ChecksumAlgorithm::Sha256,
            request.integrity.expected(),
            Some(request.integrity.algorithm()),
        )
        .map_err(OperationError::from)?;

        self.accept(
            &operation,
            input,
            verifier,
            Source::Stream(Box::pin(body)),
            terminal,
        )
        .await
    }

    pub(in crate::connection::s3) async fn accept(
        &self,
        operation: &Arc<Operation>,
        input: Arc<Submission>,
        verifier: PayloadVerifier,
        source: Source,
        terminal: impl FnOnce() -> io::Result<ExpectedDigests>,
    ) -> Result<Delivery, Error> {
        let output = self.reserve_delivery(operation, &input).await?;
        let blob_id = output.as_ref().map(|output| output.blob_id);

        let result = transfer(operation, input, verifier, source, terminal, output).await;

        let Some(blob_id) = blob_id else {
            return self.verify_replay(operation, result?).await;
        };

        if result.is_err() {
            abandon(operation, blob_id).await;
        } else {
            self.delivery_wake.notify_one();
        }

        result.map_err(Error::from)
    }

    pub(in crate::connection::s3) async fn verify_replay(
        &self,
        operation: &Arc<Operation>,
        receipt: Delivery,
    ) -> Result<Delivery, Error> {
        if receipt.state == DeliveryState::Confirmed {
            return Ok(receipt);
        }

        // The producer may release its last copy on replay. Verify the
        // retained file under its guard, using the caller's stream slot.
        let path = self.local.info.directory.clone();
        let id = receipt.delivery_id;

        match open_reader(operation, path, id.clone(), None).await {
            Ok(reader) => operation.interrupted(reader.verify_remaining()).await??,
            Err(error) if error.failure() == OperationFailure::BodyUnavailable => {}
            Err(error) => return Err(error.into()),
        }

        // A worker can claim the delivery or exit while the body is verified.
        self.recover_deliveries(operation).await?;
        Ok(operation.cache(move |db| db.replay_receipt(&id)).await?)
    }

    async fn reserve_delivery(
        &self,
        operation: &Arc<Operation>,
        input: &Arc<Submission>,
    ) -> Result<Option<Output>, Error> {
        let request = Arc::clone(input);

        if operation
            .cache(move |db| db.delivery_exists(&request))
            .await?
        {
            return Ok(None);
        }

        let request = Arc::clone(input);

        self.reserve_output(operation, move |db, id, free| {
            db.reserve_delivery(&request, id, free)
        })
        .await
    }

    pub(in crate::connection::s3) async fn reserve_output(
        &self,
        operation: &Arc<Operation>,
        reserve: impl Fn(
            &mut crate::MetadataDatabase,
            BlobId,
            u64,
        ) -> Result<Reservation, OperationError>
        + Clone
        + Send
        + 'static,
    ) -> Result<Option<Output>, Error> {
        let path = self.local.info.directory.clone();
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| OperationError::new(OperationFailure::IoError))?;
        let blob_id = BlobId::from_bytes(bytes);
        let deadline = Instant::now() + ADMISSION_TIMEOUT;

        loop {
            let (output, free) = prepare_output(operation, &path, blob_id).await?;
            let guard = Arc::clone(&output.guard);
            let reserve = reserve.clone();

            let reservation = operation
                .commit_cache(move |db| {
                    let _guard = guard;
                    reserve(db, blob_id, free)
                })
                .await?;

            match reservation {
                Reservation::Replay => return Ok(None),
                Reservation::New(Admission::Full) => return Err(Error::CapacityExceeded),
                Reservation::New(Admission::Reserved) => return Ok(Some(output)),
                Reservation::New(Admission::Evicted(victim)) => {
                    drop(output);

                    self.origin
                        .traffic
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);

                    maintenance::batch(Arc::clone(operation), path.clone(), victim.shard()).await?;

                    if Instant::now() >= deadline {
                        return Err(Error::CapacityExceeded);
                    }
                }
            }
        }
    }

    /// # Errors
    /// Reports a missing receipt, a released body or local corruption.
    pub async fn get_delivery_body(&self, delivery_id: String) -> Result<(ReadBody, u64), Error> {
        validate_delivery_id(&delivery_id)?;
        let operation = Arc::new(self.local.admit()?);

        open_body(
            operation,
            self.local.info.directory.clone(),
            delivery_id,
            None,
            Arc::clone(&self.origin.traffic),
        )
        .await
        .map_err(Error::from)
    }
}

async fn transfer(
    operation: &Arc<Operation>,
    input: Arc<Submission>,
    mut verifier: PayloadVerifier,
    mut source: Source,
    terminal: impl FnOnce() -> io::Result<ExpectedDigests>,
    output: Option<Output>,
) -> Result<Delivery, OperationError> {
    let mut chunk = vec![0; CHUNK_BYTES];
    let mut offset = 0;
    let mut number = 1;

    let length_error = if output.is_some() {
        OperationFailure::IncompleteBody
    } else {
        OperationFailure::DeliveryConflict
    };

    let mut staged = match output {
        Some(output) => Some((output.blob_id, output.stage().await?)),
        None => None,
    };

    loop {
        let length = (input.length - offset).min(input.part_bytes);
        let mut remaining = length;
        let mut blocks = Blocks::default();
        let mut part = Sha256::new();

        while remaining != 0 {
            let limit = CHUNK_BYTES.min(usize::try_from(remaining).unwrap_or(usize::MAX));

            let count = operation
                .interrupted(source.read(operation, &mut chunk[..limit]))
                .await??;

            if count == 0 {
                return Err(OperationError::new(length_error));
            }

            verifier.update(&chunk[..count])?;
            remaining -= u64::try_from(count).map_err(io::Error::other)?;

            if let Some((blob_id, mut staging)) = staged.take() {
                blocks.update(&chunk[..count]);
                part.update(&chunk[..count]);

                (staged, chunk) = native(move || {
                    staging.file.write_all(&chunk[..count])?;
                    Ok((Some((blob_id, staging)), chunk))
                })
                .await?;
            }

            operation.progressed();
            tokio::task::yield_now().await;
        }

        if let Some((blob_id, _)) = &staged {
            let blob_id = *blob_id;

            let part = Part {
                number,
                offset,
                length,
                digest: part.finalize().into(),
                etag: None,
                sent: false,
            };

            let digests = blocks.finish();

            operation
                .commit_cache(move |db| db.stage_delivery_part(blob_id, &part, &digests))
                .await?;
        }

        offset += length;

        if offset == input.length {
            break;
        }

        number += 1;
    }

    let extra = operation
        .interrupted(source.read(operation, &mut chunk[..1]))
        .await??;

    if extra != 0 {
        return Err(OperationError::new(length_error));
    }

    let terminal = terminal()
        .map_err(|error| OperationError::caused(OperationFailure::BodyReadFailed, error))?;

    let (facts, transport) = verifier.finish_with_transport(terminal)?;
    let mut checksum = ObjectChecksum::full(transport);

    if let Some(completion) = &input.completion {
        if let Some(composite) = completion.composite {
            checksum = composite;
        }

        if completion
            .expected
            .is_some_and(|expected| expected != checksum)
        {
            return Err(OperationError::new(OperationFailure::BadDigest));
        }
    }

    let Checksum::Sha256(digest) = facts.checksum() else {
        return Err(super::corrupt());
    };

    let Some((blob_id, staging)) = staged else {
        return operation
            .cache(move |db| db.replay_delivery(&input, digest, checksum))
            .await;
    };

    let mut token = [0; super::TOKEN_BYTES];
    getrandom::fill(&mut token).map_err(|_| OperationError::new(OperationFailure::IoError))?;
    let guard = staging.publish(blob_id).await?;

    operation
        .commit_cache(move |db| {
            let _guard = guard;
            db.accept_delivery(&input, blob_id, digest, token, checksum)
        })
        .await
}

pub(super) async fn open_body(
    operation: Arc<Operation>,
    path: PathBuf,
    delivery_id: String,
    part: Option<u32>,
    traffic: Arc<Traffic>,
) -> Result<(ReadBody, u64), OperationError> {
    let cancellation = operation.cancel_on_drop();
    let slot = operation.stream_slot().await?;
    let reader = open_reader(&operation, path, delivery_id, part).await?;
    let remaining = reader.remaining();

    Ok((
        reader.body(operation, cancellation, slot, traffic, remaining),
        remaining,
    ))
}

async fn open_reader(
    operation: &Arc<Operation>,
    path: PathBuf,
    delivery_id: String,
    part: Option<u32>,
) -> Result<Reader, OperationError> {
    let target = delivery_id.clone();
    let candidate = operation.cache(move |db| db.delivery_body(&target)).await?;
    let guard = acquire(Arc::clone(operation), path.clone(), candidate.blob_id).await?;

    let selected = operation
        .cache(move |db| db.delivery_body(&delivery_id))
        .await?;

    if selected.blob_id != candidate.blob_id {
        return Err(super::corrupt());
    }

    Reader::delivery(Arc::clone(operation), path, guard, selected, part).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_size_keeps_every_delivery_within_the_s3_part_limit() {
        for length in [
            0,
            5 << 20,
            PUT_MAX_BYTES,
            PUT_MAX_BYTES + 1,
            10_000 * (64 << 20),
            DELIVERY_MAX_BYTES,
        ] {
            let size = part_bytes(length);
            assert!((5 << 20..=PUT_MAX_BYTES).contains(&size));
            assert!(size.is_multiple_of(1 << 20));
            assert!(length.div_ceil(size) <= 10_000);
            assert_eq!(length <= size, length <= PUT_MAX_BYTES);
        }
    }
}
