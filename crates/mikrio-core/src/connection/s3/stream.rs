//! Both sources answer one bounded pull at a time through the ordinary cursor.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::SemaphorePermit;

use super::{Error, Facts, Leader, Traffic};
use crate::body::ReadBody;
use crate::connection::objects::reader::response_body;
use crate::connection::objects::write::{Output, Staging};
use crate::connection::objects::{acquire, native};
use crate::connection::{ADMISSION_TIMEOUT, CancelOnDrop, Operation, maintenance};
use crate::integrity::{
    Checksum, ChecksumAlgorithm, ChecksumType, ExpectedDigests, PayloadVerifier,
};
use crate::metadata::cache::local::Payload;
use crate::metadata::cache::{Admission, Claim, Entry, Epoch, Selection};
use crate::{BlobId, Guard, OperationError, OperationFailure};

pub(super) const BLOCK_BYTES: usize = 1 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Fill {
    staging: Staging,
    selection: Selection,
    claim: Claim,
    pub(super) blob_id: BlobId,
    facts: Facts,
    blocks: Blocks,
}

#[derive(Default)]
pub(super) struct Blocks {
    block: Sha256,
    buffered: usize,
    digests: Vec<u8>,
}

pub(super) async fn prepare_output(
    operation: &Arc<Operation>,
    path: &Path,
    blob_id: BlobId,
) -> Result<(Output, u64), OperationError> {
    let path = path.to_owned();
    let guard = acquire(Arc::clone(operation), path.clone(), blob_id).await?;

    let output = Output {
        operation: Arc::clone(operation),
        path: path.clone(),
        blob_id,
        guard,
    };

    if !output.available().await? {
        return Err(OperationError::new(OperationFailure::StoreBusy));
    }

    let free = native(move || Ok(crate::filesystem::volume(&path)?.1)).await?;
    Ok((output, free))
}

impl Fill {
    pub(super) async fn reserve(
        operation: &Arc<Operation>,
        path: PathBuf,
        selection: Selection,
        mut claim: Claim,
        facts: &Facts,
        traffic: &Traffic,
    ) -> Result<Option<Self>, OperationError> {
        let deadline = tokio::time::Instant::now() + ADMISSION_TIMEOUT;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
        let blob_id = BlobId::from_bytes(bytes);
        let length = facts.content_length;

        loop {
            let (output, free) = prepare_output(operation, &path, blob_id).await?;
            let guard = Arc::clone(&output.guard);
            let target = selection.clone();

            let result = operation
                .commit_cache(move |db| {
                    let _guard = guard;
                    db.reserve_cache(&target, claim, blob_id, length, free)
                })
                .await?;

            match result {
                Admission::Full => return Ok(None),
                Admission::Evicted(victim) => {
                    drop(output);
                    traffic.evictions.fetch_add(1, Ordering::Relaxed);

                    if claim.predecessor == Some(victim) {
                        claim.predecessor = None;
                    }

                    maintenance::batch(Arc::clone(operation), path.clone(), victim.shard()).await?;

                    if tokio::time::Instant::now() >= deadline {
                        return Err(OperationError::new(OperationFailure::StoreBusy));
                    }
                }
                Admission::Reserved => {
                    let staging = match output.stage().await {
                        Ok(staging) => staging,
                        Err(error) => {
                            abandon(operation, blob_id).await;
                            return Err(error);
                        }
                    };

                    return Ok(Some(Self {
                        staging,
                        selection,
                        claim,
                        blob_id,
                        facts: facts.clone(),
                        blocks: Blocks::default(),
                    }));
                }
            }
        }
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), OperationError> {
        self.staging.file.write_all(bytes)?;
        self.blocks.update(bytes);
        Ok(())
    }

    async fn publish(self, operation: &Arc<Operation>) -> Result<bool, OperationError> {
        let digests = self.blocks.finish();

        let guard = match self.staging.publish(self.blob_id).await {
            Ok(guard) => guard,
            Err(error) => {
                abandon(operation, self.blob_id).await;
                return Err(error);
            }
        };

        operation
            .commit_cache(move |db| {
                let _guard = guard;

                db.publish_cache(
                    &self.selection,
                    self.claim,
                    self.blob_id,
                    &self.facts,
                    &digests,
                )
            })
            .await
    }
}

// Retire only unreferenced staging. A lost commit reply can leave an accepted
// delivery, and failed cleanup stays charged until the guarded sweep.
pub(super) async fn abandon(operation: &Arc<Operation>, id: BlobId) {
    let _retired = operation.cache(move |db| db.retire_cache(id)).await;
    operation.state.context.wake_maintenance.notify_one();
}

pub(super) struct Download {
    source: Box<dyn AsyncRead + Unpin + Send>,
    remaining: u64,
    verifier: Option<PayloadVerifier>,
    traffic: Arc<Traffic>,
    fill: Option<Fill>,
    leader: Option<Leader>,
}

impl Download {
    pub(super) fn new(
        body: ByteStream,
        facts: &Facts,
        traffic: Arc<Traffic>,
        fill: Option<Fill>,
        leader: Option<Leader>,
    ) -> Result<Self, Error> {
        let mut verifier = None;

        if facts.content_range.is_none()
            && facts.checksum_type != Some(ChecksumType::Composite)
            && let Some((name, value)) = facts.checksums.first_key_value()
            && let Ok(algorithm) = ChecksumAlgorithm::parse(name)
        {
            let digest = Checksum::parse(algorithm, value).map_err(|_| Error::InvalidResponse)?;

            let expected =
                ExpectedDigests::parse(None, Some(digest)).map_err(|_| Error::InvalidResponse)?;

            verifier = Some(
                PayloadVerifier::new(
                    Some(facts.content_length),
                    facts.content_length,
                    algorithm,
                    expected,
                )
                .map_err(|_| Error::InvalidResponse)?,
            );
        }

        Ok(Self {
            source: Box::new(body.into_async_read()),
            remaining: facts.content_length,
            verifier,
            traffic,
            fill,
            leader,
        })
    }

    pub(super) async fn body(
        mut self,
        operation: Arc<Operation>,
        cancellation: CancelOnDrop,
        slot: SemaphorePermit<'static>,
    ) -> Result<ReadBody, Error> {
        let remaining = self.remaining;

        if remaining == 0 {
            self.finish(&operation).await?;
        }

        Ok(response_body(
            operation,
            cancellation,
            remaining,
            move |mut receiver, operation| async move {
                let _slot = slot;

                while self.remaining > 0 {
                    let Ok(Some(work)) = operation.interrupted(receiver.recv()).await else {
                        break;
                    };

                    let result = self
                        .read(&operation, work.length)
                        .await
                        .map(|bytes| (bytes, self.remaining == 0));

                    let failed = result.is_err();

                    if work.reply.send(result).is_err() || failed {
                        break;
                    }
                }

                if let Some(fill) = self.fill.take() {
                    let id = fill.blob_id;
                    drop(fill);
                    abandon(&operation, id).await;
                }

                Ok(())
            },
        ))
    }

    async fn pull(
        &mut self,
        operation: &Operation,
        buffer: &mut [u8],
    ) -> Result<usize, OperationError> {
        let count = operation
            .interrupted(tokio::time::timeout(READ_TIMEOUT, self.source.read(buffer)))
            .await?
            .map_err(|_| OperationError::new(OperationFailure::BodyReadFailed))?
            .map_err(|_| OperationError::new(OperationFailure::BodyReadFailed))?;

        self.traffic.remote_read_bytes.fetch_add(
            u64::try_from(count).map_err(io::Error::other)?,
            Ordering::Relaxed,
        );

        Ok(count)
    }

    async fn read(
        &mut self,
        operation: &Arc<Operation>,
        length: usize,
    ) -> Result<Vec<u8>, OperationError> {
        let limit = length.min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let mut bytes = vec![0; limit];
        let count = self.pull(operation, &mut bytes).await?;

        if count == 0 {
            return Err(OperationError::new(OperationFailure::IncompleteBody));
        }

        bytes.truncate(count);
        self.remaining -= u64::try_from(count).map_err(io::Error::other)?;

        if let Some(verifier) = &mut self.verifier {
            verifier.update(&bytes)?;
        }

        if let Some(mut fill) = self.fill.take() {
            // A failed disk write must leave this very same origin chunk usable.
            let id = fill.blob_id;
            let chunk = Arc::new(bytes);
            let writing = Arc::clone(&chunk);

            self.fill = native(move || {
                fill.append(&writing)?;
                Ok(fill)
            })
            .await
            .ok();

            if self.fill.is_none() {
                abandon(operation, id).await;
            }

            bytes = Arc::unwrap_or_clone(chunk);
        }

        if self.remaining == 0 {
            self.finish(operation).await?;
        }

        Ok(bytes)
    }

    async fn finish(&mut self, operation: &Arc<Operation>) -> Result<(), OperationError> {
        // The last data chunk is not acknowledged until the transport terminates,
        // including checksum validation and any optional local publication.
        if self.pull(operation, &mut [0]).await? != 0 {
            return Err(OperationError::new(OperationFailure::IncompleteBody));
        }

        if let Some(verifier) = self.verifier.take() {
            verifier.finish(ExpectedDigests::default())?;
        }

        let published = match self.fill.take() {
            Some(fill) => fill.publish(operation).await.unwrap_or(false),
            None => false,
        };

        if !published {
            self.traffic.bypasses.fetch_add(1, Ordering::Relaxed);
        }

        operation.state.context.wake_maintenance.notify_one();
        self.leader = None;
        Ok(())
    }
}

// The file closes before its guard. A single block is verified before any of
// it is copied to the caller, even when the caller requests one byte at a time.
pub(super) struct Reader {
    file: std::fs::File,
    _guard: Arc<Guard>,
    owner: Arc<Operation>,
    blob_id: BlobId,
    digests: Vec<u8>,
    delivery_part: Option<u32>,
    block: Vec<u8>,
    position: usize,
    index: usize,
    remaining: u64,
}

impl Reader {
    pub(super) async fn open(
        operation: &Arc<Operation>,
        path: &Path,
        selection: &Selection,
        entry: Entry,
        epoch: Epoch,
        response: Option<String>,
    ) -> Result<Self, OperationError> {
        let id = entry.blob_id;
        let guard = acquire(Arc::clone(operation), path.to_owned(), id).await?;
        let key = selection.clone();

        if !operation
            .cache(move |db| db.touch_cache(&key, id, epoch, response.as_deref()))
            .await?
        {
            return Err(OperationError::new(OperationFailure::StoreBusy));
        }

        let result = Self::snapshot(
            Arc::clone(operation),
            path.to_owned(),
            guard,
            Payload::Retained {
                id,
                length: entry.length,
                digests: entry.digests,
            },
            0,
        )
        .await;

        if result.is_err() {
            let _retired = operation.cache(move |db| db.retire_cache(id)).await;
        }

        result
    }

    pub(super) async fn delivery(
        operation: Arc<Operation>,
        path: PathBuf,
        guard: Arc<Guard>,
        body: crate::metadata::cache::delivery::Body,
        part: Option<u32>,
    ) -> Result<Self, OperationError> {
        let offset = u64::from(part.unwrap_or(1) - 1)
            .checked_mul(body.part_bytes)
            .ok_or_else(|| OperationError::new(OperationFailure::StoreCorrupt))?;

        let part_bytes = body.part_bytes;

        let mut reader =
            Self::snapshot(operation, path, guard, Payload::Delivery(body), offset).await?;

        if part.is_some() {
            reader.remaining = reader.remaining.min(part_bytes);
        }

        Ok(reader)
    }

    pub(super) async fn snapshot(
        operation: Arc<Operation>,
        path: PathBuf,
        guard: Arc<Guard>,
        payload: Payload,
        offset: u64,
    ) -> Result<Self, OperationError> {
        let corrupt = || OperationError::new(OperationFailure::StoreCorrupt);

        let (id, length, digests, delivery_part, within_part) = match payload {
            Payload::Retained {
                id,
                length,
                digests,
            } => (id, length, digests, None, offset),
            Payload::Delivery(body) => {
                let number = u32::try_from(offset / body.part_bytes + 1).map_err(|_| corrupt())?;

                let digests = operation
                    .cache(move |db| db.delivery_digests(body.blob_id, number))
                    .await?;

                (
                    body.blob_id,
                    body.length,
                    digests,
                    Some(number + 1),
                    offset % body.part_bytes,
                )
            }
        };

        // A slice must verify both edge blocks in full before exposing bytes.
        let skip = usize::try_from(offset % (1 << 20)).map_err(|_| corrupt())?;
        let start = offset - offset % (1 << 20);
        let index = usize::try_from((within_part >> 20) * 32).map_err(|_| corrupt())?;

        let owner = Arc::clone(&operation);

        let result = native(move || {
            let mut file = operation.open_payload(&path, id, length)?;

            if offset > length {
                return Err(corrupt());
            }

            file.seek(SeekFrom::Start(start))?;

            let mut reader = Self {
                file,
                _guard: guard,
                owner: operation,
                remaining: length - start,
                blob_id: id,
                digests,
                delivery_part,
                block: Vec::new(),
                position: 0,
                index,
            };

            reader.verify_block()?;
            reader.position = skip;
            reader.remaining = length - offset;
            Ok(reader)
        })
        .await;

        Self::checked(&owner, id, result).await
    }

    async fn checked(
        owner: &Arc<Operation>,
        id: BlobId,
        result: Result<Self, OperationError>,
    ) -> Result<Self, OperationError> {
        if let Err(error) = &result
            && error.failure() == OperationFailure::StoreCorrupt
        {
            owner.cache(move |db| db.quarantine(id)).await?;
        }

        result
    }

    async fn next_block(mut self) -> Result<Self, OperationError> {
        if self.index == self.digests.len()
            && let Some(number) = self.delivery_part
        {
            let id = self.blob_id;

            self.digests = self
                .owner
                .cache(move |db| db.delivery_digests(id, number))
                .await?;

            self.index = 0;
            self.delivery_part = Some(number + 1);
        }

        let owner = Arc::clone(&self.owner);
        let id = self.blob_id;

        let result = native(move || {
            self.verify_block()?;
            Ok(self)
        })
        .await;

        Self::checked(&owner, id, result).await
    }

    pub(in crate::connection::s3) async fn copy_into(
        mut self,
        buffer: &mut [u8],
    ) -> Result<(Self, usize), OperationError> {
        if self.position == self.block.len() && self.remaining > 0 {
            self = self.next_block().await?;
        }

        let count = buffer.len().min(self.block.len() - self.position);
        buffer[..count].copy_from_slice(&self.block[self.position..self.position + count]);
        self.position += count;
        self.remaining -= u64::try_from(count).map_err(io::Error::other)?;
        Ok((self, count))
    }

    pub(super) const fn remaining(&self) -> u64 {
        self.remaining
    }

    pub(super) async fn verify_remaining(mut self) -> Result<(), OperationError> {
        // Opening the reader already verified its first block.
        while self.remaining > 0 {
            let count =
                u64::try_from(self.block.len() - self.position).map_err(io::Error::other)?;

            if self.remaining <= count {
                break;
            }

            self.remaining -= count;
            self.owner.progressed();
            self = self.next_block().await?;
        }

        Ok(())
    }

    fn verify_block(&mut self) -> Result<(), OperationError> {
        if self.remaining == 0 {
            return Ok(());
        }

        self.block.resize(
            BLOCK_BYTES.min(usize::try_from(self.remaining).unwrap_or(usize::MAX)),
            0,
        );

        self.file.read_exact(&mut self.block)?;
        let digest = Sha256::digest(&self.block);

        if self.digests.get(self.index..self.index + 32) != Some(digest.as_slice()) {
            return Err(OperationError::new(OperationFailure::StoreCorrupt));
        }

        self.position = 0;
        self.index += 32;
        Ok(())
    }

    pub(super) fn body(
        mut self,
        operation: Arc<Operation>,
        cancellation: CancelOnDrop,
        slot: SemaphorePermit<'static>,
        traffic: Arc<Traffic>,
        length: u64,
    ) -> ReadBody {
        response_body(
            operation,
            cancellation,
            length,
            move |mut receiver, operation| async move {
                let _slot = slot;
                let id = self.blob_id;

                let mut left = length;

                while left > 0 {
                    let Ok(Some(work)) = operation.interrupted(receiver.recv()).await else {
                        break;
                    };

                    if self.position == self.block.len() {
                        let cache = self.delivery_part.is_none();

                        match self.next_block().await {
                            Ok(reader) => self = reader,
                            Err(error) => {
                                if cache {
                                    let _retired =
                                        operation.cache(move |db| db.retire_cache(id)).await;
                                }

                                let _delivery = work.reply.send(Err(error));
                                break;
                            }
                        }
                    }

                    let count = work
                        .length
                        .min(self.block.len() - self.position)
                        .min(usize::try_from(left).unwrap_or(usize::MAX));

                    let bytes = self.block[self.position..self.position + count].to_vec();
                    self.position += count;
                    let count = u64::try_from(count).map_err(io::Error::other)?;
                    self.remaining -= count;
                    left -= count;

                    if work.reply.send(Ok((bytes, left == 0))).is_err() {
                        break;
                    }

                    traffic.local_read_bytes.fetch_add(count, Ordering::Relaxed);
                }

                Ok(())
            },
        )
    }
}

impl Blocks {
    pub(super) fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let count = bytes.len().min(BLOCK_BYTES - self.buffered);
            self.block.update(&bytes[..count]);
            self.buffered += count;
            bytes = &bytes[count..];

            if self.buffered == BLOCK_BYTES {
                self.digests.extend_from_slice(&self.block.finalize_reset());
                self.buffered = 0;
            }
        }
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        if self.buffered > 0 {
            self.digests.extend_from_slice(&self.block.finalize());
        }

        self.digests
    }
}
