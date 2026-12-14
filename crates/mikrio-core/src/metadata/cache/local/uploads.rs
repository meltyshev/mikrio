//! Local upload ownership. A revision fences the entire selected manifest
//! while the connection assembles the immutable delivery outside SQLite.

use rusqlite::{OptionalExtension, Row, Transaction, params};
use sha2::{Digest, Sha256};

use super::{
    MetadataDatabase, OperationError, OperationFailure, Payload, bytes, check_incumbent, corrupt,
    release_parts,
};
use crate::integrity::{Checksum, ChecksumAlgorithm, ChecksumType, ObjectChecksum, PayloadFacts};
use crate::metadata::cache::delivery::{Completion, Reservation, conflict, replay_receipt};
use crate::metadata::cache::{Selection, now, reserve, retire, stored};
use crate::metadata::namespace::{common_prefix, successor};
use crate::multipart::{
    CompleteRequest, CreatedUpload, ListPartsRequest, ListUploadsRequest, ListedPart,
    MultipartChecksum, PartNumber, UploadMarker, UploadRequest,
};
use crate::object::ByteLength;
use crate::s3::{DELIVERY_MAX_BYTES, Delivery, PartPage, UploadPage, UploadSummary};
use crate::{BlobId, EpochMillis, UploadId};

pub(crate) enum LocalCompletion {
    Replay(Delivery),
    Assemble {
        completion: Completion,
        representation: Vec<u8>,
        parts: Vec<BlobId>,
        length: u64,
        algorithm: ChecksumAlgorithm,
    },
}

fn missing() -> OperationError {
    OperationError::new(OperationFailure::NoSuchUpload)
}

fn selection(row: &Row<'_>) -> Result<MultipartChecksum, OperationError> {
    let algorithm = ChecksumAlgorithm::parse(&row.get::<_, String>(0)?).map_err(|_| corrupt())?;

    let mode = if row.get::<_, bool>(1)? {
        ChecksumType::Composite
    } else {
        ChecksumType::FullObject
    };

    if row.get::<_, bool>(2)? {
        return MultipartChecksum::new(algorithm, mode).map_err(|_| corrupt());
    }

    let default = MultipartChecksum::resolve(None, None).map_err(|_| corrupt())?;

    if default.algorithm() != algorithm || default.checksum_type() != mode {
        return Err(corrupt());
    }

    Ok(default)
}

fn active(
    tx: &Transaction<'_>,
    upload: &UploadRequest<String>,
) -> Result<MultipartChecksum, OperationError> {
    let mut statement = tx.prepare_cached(
        "SELECT algorithm, composite, explicit FROM local_uploads
         WHERE upload_id = ?1 AND key = ?2 AND delivery_id IS NULL",
    )?;

    let mut rows = statement.query(params![upload.upload_id, upload.key.as_str().as_bytes()])?;
    selection(rows.next()?.ok_or_else(missing)?)
}

fn part(row: &Row<'_>, algorithm: ChecksumAlgorithm) -> Result<ListedPart, OperationError> {
    Ok(ListedPart {
        part_number: PartNumber::new(row.get(0)?).map_err(|_| corrupt())?,
        size: ByteLength::new(bytes(row, 1)?).map_err(|_| corrupt())?,
        etag: row.get(2)?,
        checksum: Checksum::parse(algorithm, &row.get::<_, String>(3)?).map_err(|_| corrupt())?,
        last_modified: EpochMillis::new(row.get(4)?).map_err(|_| corrupt())?,
    })
}

impl MetadataDatabase {
    pub(crate) fn create_local_upload(
        &mut self,
        key: &str,
        representation: &[u8],
        checksum: MultipartChecksum,
    ) -> Result<CreatedUpload<String>, OperationError> {
        let initiated = now()?;
        let mut entropy = [0; 16];

        getrandom::fill(&mut entropy)
            .map_err(|_| OperationError::new(OperationFailure::IoError))?;

        let upload_id = format!("mikrio-{}", UploadId::new(initiated, entropy));

        self.write(|tx| {
            check_incumbent(tx, key.as_bytes())?;

            let reserved = tx
                .prepare_cached(
                    "SELECT 1 FROM deliveries WHERE key = ?1
                     UNION ALL SELECT 1 FROM local_uploads WHERE key = ?1
                     UNION ALL SELECT 1 FROM blobs WHERE target_key = ?1
                     AND state = 'reserved' AND write_kind = 'delivery'",
                )?
                .exists([key.as_bytes()])?;

            if reserved {
                return Err(conflict());
            }

            tx.execute(
                "INSERT INTO local_uploads (upload_id, key, representation, algorithm,
                 composite, explicit, initiated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    upload_id,
                    key.as_bytes(),
                    representation,
                    checksum.algorithm().as_str(),
                    checksum.checksum_type() == ChecksumType::Composite,
                    checksum.is_explicit(),
                    initiated.get(),
                ],
            )?;

            Ok(CreatedUpload {
                upload_id,
                checksum,
            })
        })
    }

    pub(crate) fn abort_local_upload(
        &mut self,
        upload: &UploadRequest<String>,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            active(tx, upload)?;
            release_parts(tx, &upload.upload_id)?;

            tx.execute(
                "DELETE FROM local_uploads WHERE upload_id = ?1",
                [&upload.upload_id],
            )?;

            Ok(())
        })
    }

    pub(crate) fn local_upload(
        &mut self,
        upload: &UploadRequest<String>,
    ) -> Result<MultipartChecksum, OperationError> {
        self.read(|tx| active(tx, upload))
    }

    pub(crate) fn reserve_local_part(
        &mut self,
        upload: &UploadRequest<String>,
        length: u64,
        blob_id: BlobId,
        free: u64,
    ) -> Result<Reservation, OperationError> {
        self.write(|tx| {
            active(tx, upload)?;

            let target = Selection {
                key: upload.key.as_str().to_owned(),
                selector: String::new(),
            };

            reserve(tx, &target, None, blob_id, length, free).map(Reservation::New)
        })
    }

    pub(crate) fn publish_local_part(
        &mut self,
        upload: &UploadRequest<String>,
        number: PartNumber,
        id: BlobId,
        facts: &PayloadFacts,
        digests: &[u8],
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            active(tx, upload)?;

            let changed = tx.execute(
                "UPDATE blobs SET state = 'ready', gc_pending = 0, block_digests = ?2
                 WHERE blob_id = ?1 AND state = 'reserved' AND target_key = ?3 AND selector = ''
                 AND write_kind = 'cache_fill' AND byte_length = ?4",
                params![
                    id.as_bytes().as_slice(),
                    digests,
                    upload.key.as_str().as_bytes(),
                    stored(facts.length())?,
                ],
            )?;

            if changed != 1 {
                return Err(corrupt());
            }

            let previous = tx
                .query_row(
                    "DELETE FROM local_parts WHERE upload_id = ?1 AND part_number = ?2
                     RETURNING blob_id",
                    params![upload.upload_id, number.get()],
                    |row| row.get(0),
                )
                .optional()?;

            if let Some(old) = previous {
                retire(tx, BlobId::from_bytes(old))?;
            }

            tx.execute(
                "INSERT INTO local_parts
                 (upload_id, part_number, blob_id, etag, checksum, modified_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    upload.upload_id,
                    number.get(),
                    id.as_bytes().as_slice(),
                    facts.etag(),
                    facts.checksum().encode(),
                    now()?.get(),
                ],
            )?;

            tx.execute(
                "UPDATE local_uploads SET revision = revision + 1 WHERE upload_id = ?1",
                [&upload.upload_id],
            )?;

            Ok(())
        })
    }

    pub(crate) fn local_part_payload(&mut self, id: BlobId) -> Result<Payload, OperationError> {
        self.read(|tx| {
            let (length, digests, quarantined) = tx
                .query_row(
                    "SELECT b.byte_length, b.block_digests, b.quarantined
                     FROM local_parts p JOIN blobs b USING (blob_id)
                     WHERE b.blob_id = ?1 AND b.state = 'ready'",
                    [id.as_bytes().as_slice()],
                    |row| Ok((bytes(row, 0)?, row.get(1)?, row.get::<_, bool>(2)?)),
                )
                .optional()?
                .ok_or_else(|| OperationError::new(OperationFailure::OperationAborted))?;

            if quarantined {
                return Err(corrupt());
            }

            Ok(Payload::Retained {
                id,
                length,
                digests,
            })
        })
    }

    pub(crate) fn local_parts(
        &mut self,
        request: &ListPartsRequest<String>,
    ) -> Result<PartPage, OperationError> {
        self.read(|tx| {
            let checksum = active(tx, &request.upload)?;
            let limit = usize::try_from(request.max_parts.get()).map_err(|_| corrupt())?;

            let mut statement = tx.prepare_cached(
                "SELECT part_number, byte_length, etag, checksum, modified_ms
                 FROM local_parts JOIN blobs USING (blob_id)
                 WHERE upload_id = ?1 AND part_number > ?2 ORDER BY part_number LIMIT ?3",
            )?;

            let mut rows = statement.query(params![
                request.upload.upload_id,
                request.part_number_marker,
                request.max_parts.get() + 1,
            ])?;

            let mut parts = Vec::<ListedPart>::new();
            let mut next_part_number_marker = None;

            while let Some(row) = rows.next()? {
                if parts.len() == limit {
                    next_part_number_marker = parts.last().map(|part| part.part_number.get());
                    break;
                }

                parts.push(part(row, checksum.algorithm())?);
            }

            Ok(PartPage {
                parts,
                next_part_number_marker,
                checksum,
                initiator: None,
                owner: None,
                storage_class: Some("STANDARD".to_owned()),
            })
        })
    }

    pub(crate) fn local_uploads(
        &mut self,
        request: &ListUploadsRequest,
    ) -> Result<UploadPage, OperationError> {
        self.read(|tx| {
            let mut statement = tx.prepare_cached(
                "SELECT algorithm, composite, explicit, key, upload_id, initiated_ms
                 FROM local_uploads WHERE key >= ?1 AND delivery_id IS NULL
                 ORDER BY key LIMIT 1",
            )?;

            let prefix = request.prefix.as_deref().unwrap_or_default();

            let delimiter = request
                .delimiter
                .as_deref()
                .filter(|value| !value.is_empty());

            let mut lower = prefix.as_bytes().to_vec();
            let limit = usize::try_from(request.max_uploads.get()).map_err(|_| corrupt())?;

            let mut page = UploadPage {
                uploads: Vec::new(),
                common_prefixes: Vec::new(),
                next_marker: None,
            };

            let mut marker = None;

            if let Some(key) = &request.key_marker
                && key.as_str() >= prefix
            {
                lower = key.as_bytes().to_vec();
            }

            loop {
                let mut rows = statement.query([&lower])?;
                let Some(row) = rows.next()? else { break };
                let key = String::from_utf8(row.get(3)?).map_err(|_| corrupt())?;

                if !key.starts_with(prefix) {
                    break;
                }

                let upload_id: String = row.get(4)?;
                let group = common_prefix(&key, prefix, delimiter);

                if let Some(group) = group {
                    lower = successor(group.as_bytes()).ok_or_else(corrupt)?;

                    if request
                        .key_marker
                        .as_deref()
                        .is_some_and(|after| group <= after)
                    {
                        continue;
                    }
                } else {
                    lower = key.as_bytes().to_vec();
                    lower.push(0);

                    let after = request.upload_id_marker.as_ref();

                    if request.key_marker.as_ref() == Some(&key)
                        && after.is_none_or(|marker| &upload_id <= marker)
                    {
                        continue;
                    }
                }

                if limit == page.uploads.len() + page.common_prefixes.len() {
                    page.next_marker = marker;
                    break;
                }

                if let Some(group) = group {
                    marker = Some(UploadMarker {
                        key: group.to_owned(),
                        upload_id: None,
                    });

                    page.common_prefixes.push(group.to_owned());
                    continue;
                }

                marker = Some(UploadMarker {
                    key: key.clone(),
                    upload_id: Some(upload_id.clone()),
                });

                let checksum = selection(row)?;

                page.uploads.push(UploadSummary {
                    key,
                    upload_id,
                    initiated: EpochMillis::new(row.get(5)?).map_err(|_| corrupt())?,
                    checksum_algorithm: Some(checksum.algorithm()),
                    checksum_type: Some(checksum.checksum_type()),
                    initiator: None,
                    owner: None,
                    storage_class: Some("STANDARD".to_owned()),
                });
            }

            Ok(page)
        })
    }

    pub(crate) fn select_local_completion(
        &mut self,
        request: &CompleteRequest<String>,
    ) -> Result<LocalCompletion, OperationError> {
        let manifest = fingerprint(request)?;

        self.read(|tx| {
            let mut statement = tx.prepare_cached(
                "SELECT algorithm, composite, explicit, representation, revision,
                        delivery_id, manifest
                 FROM local_uploads WHERE upload_id = ?1 AND key = ?2",
            )?;

            let upload_id = &request.upload.upload_id;
            let key = request.upload.key.as_str();
            let mut rows = statement.query(params![upload_id, key.as_bytes()])?;
            let row = rows.next()?.ok_or_else(missing)?;

            if let Some(id) = row.get::<_, Option<String>>(5)? {
                if row.get::<_, [u8; 32]>(6)? != manifest {
                    return Err(conflict());
                }

                return replay_receipt(tx, &id).map(LocalCompletion::Replay);
            }

            let checksum = selection(row)?;
            request.validate_checksum(checksum)?;

            let requested = request.parts.parts();
            let mut parts = Vec::with_capacity(requested.len());
            let mut checksums = Vec::new();
            let mut length = 0_u64;

            let mut selected = tx.prepare_cached(
                "SELECT part_number, byte_length, etag, checksum, modified_ms, blob_id
                 FROM local_parts JOIN blobs USING (blob_id)
                 WHERE upload_id = ?1 AND part_number = ?2",
            )?;

            for (index, part_request) in requested.iter().enumerate() {
                part_request.validate_position(index, checksum)?;
                let number = part_request.part_number.get();
                let mut entries = selected.query(params![upload_id, number])?;

                let entry = entries
                    .next()?
                    .ok_or_else(|| OperationError::new(OperationFailure::InvalidPart))?;

                let current = part(entry, checksum.algorithm())?;
                let is_last = index + 1 == requested.len();
                part_request.validate(&current, checksum, is_last)?;

                length = length
                    .checked_add(current.size.get())
                    .filter(|value| *value <= DELIVERY_MAX_BYTES)
                    .ok_or_else(|| OperationError::new(OperationFailure::EntityTooLarge))?;

                if checksum.checksum_type() == ChecksumType::Composite {
                    checksums.push(current.checksum);
                }

                parts.push(BlobId::from_bytes(entry.get(5)?));
            }

            if request
                .content_length
                .is_some_and(|value| value.get() != length)
            {
                return Err(OperationError::new(OperationFailure::InvalidRequest));
            }

            let composite = if checksum.checksum_type() == ChecksumType::Composite {
                Some(ObjectChecksum::composite(checksum.algorithm(), checksums)?)
            } else {
                None
            };

            Ok(LocalCompletion::Assemble {
                representation: row.get(3)?,
                completion: Completion {
                    upload_id: upload_id.clone(),
                    manifest,
                    revision: row.get(4)?,
                    composite,
                    expected: request.checksum,
                },
                parts,
                length,
                algorithm: checksum.algorithm(),
            })
        })
    }
}

// Include assertions as well as part numbers and quoted validators. The upload
// row binds this digest to the destination and immutable initiation metadata.
fn fingerprint(request: &CompleteRequest<String>) -> Result<[u8; 32], OperationError> {
    let mut hash = Sha256::new();

    hash.update(
        request
            .content_length
            .map_or(u64::MAX, ByteLength::get)
            .to_be_bytes(),
    );

    hash.update([match request.checksum_type {
        None => 0,
        Some(ChecksumType::FullObject) => 1,
        Some(ChecksumType::Composite) => 2,
    }]);

    hash_checksum(&mut hash, request.checksum.map(ObjectChecksum::digest));

    let part_count = request
        .checksum
        .and_then(ObjectChecksum::part_count)
        .unwrap_or(0);

    hash.update(part_count.to_be_bytes());

    let count = u32::try_from(request.parts.parts().len()).map_err(|_| corrupt())?;
    hash.update(count.to_be_bytes());

    for part in request.parts.parts() {
        hash.update(part.part_number.get().to_be_bytes());
        let length = u16::try_from(part.etag.len()).map_err(|_| corrupt())?;
        hash.update(length.to_be_bytes());
        hash.update(part.etag.as_bytes());

        hash_checksum(&mut hash, part.checksum);
    }

    Ok(hash.finalize().into())
}

// Algorithm names are nonempty ASCII and determine the exact digest length.
fn hash_checksum(hash: &mut Sha256, checksum: Option<Checksum>) {
    if let Some(value) = checksum {
        hash.update(value.algorithm().as_str());
        hash.update([0]);
        hash.update(value.as_bytes());
    } else {
        hash.update([0]);
    }
}
