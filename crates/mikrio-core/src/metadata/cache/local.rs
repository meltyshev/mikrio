//! Local selection and publication share the S3 payload ledger.

use rusqlite::{OptionalExtension, Transaction, params};

use super::{MetadataDatabase, OperationError, bytes, corrupt, delivery::Body};
use crate::integrity::{ChecksumAlgorithm, ChecksumType, ObjectChecksum};
use crate::s3::{DeliveryState, Facts};
use crate::{BlobId, EpochMillis, OperationFailure};

mod listing;
mod uploads;

pub(crate) use uploads::LocalCompletion;

pub(crate) enum Payload {
    Delivery(Body),
    Retained {
        id: BlobId,
        length: u64,
        digests: Vec<u8>,
    },
}

pub(crate) fn delivery_etag(sha256: &str) -> String {
    format!("\"mikrio-{sha256}\"")
}

pub(crate) struct Pending {
    pub etag: String,
    pub delivery_id: String,
    pub state: DeliveryState,
    pub accepted_at: EpochMillis,
    pub representation: Vec<u8>,
    pub checksum: ObjectChecksum,
    pub body: Body,
}

pub(crate) enum Snapshot {
    Pending(Pending),
    Retained(Box<Facts>, Payload),
}

fn selected(
    tx: &Transaction<'_>,
    key: &str,
    offline: bool,
) -> Result<Option<(BlobId, bool)>, OperationError> {
    Ok(tx
        .prepare_cached(
            "SELECT o.blob_id, b.quarantined FROM local_objects o
             LEFT JOIN blobs b USING (blob_id)
             WHERE o.key = ?1 AND (?2 OR o.priority = 0)
             ORDER BY o.priority LIMIT 1",
        )?
        .query_row(params![key.as_bytes(), offline], |row| {
            Ok((BlobId::from_bytes(row.get(0)?), row.get(1)?))
        })
        .optional()?)
}

pub(super) fn record_incumbent(tx: &Transaction<'_>, key: &str) -> Result<(), OperationError> {
    tx.prepare_cached(
        "INSERT INTO cache_keys (key, epoch, incumbent) VALUES (?1, 1, 1)
         ON CONFLICT(key) DO UPDATE SET incumbent = 1 WHERE incumbent = 0",
    )?
    .execute([key.as_bytes()])?;

    Ok(())
}

pub(super) fn checksum(algorithm: &str, value: &str) -> Result<ObjectChecksum, OperationError> {
    let algorithm = ChecksumAlgorithm::parse(algorithm).map_err(|_| corrupt())?;

    let mode = if value.contains('-') {
        ChecksumType::Composite
    } else {
        ChecksumType::FullObject
    };

    ObjectChecksum::parse(algorithm, mode, value).map_err(|_| corrupt())
}

impl MetadataDatabase {
    pub(crate) fn record_incumbents(&mut self, keys: &[String]) -> Result<(), OperationError> {
        self.write(|tx| {
            for key in keys {
                record_incumbent(tx, key)?;
            }

            Ok(())
        })
    }

    pub(crate) fn quarantine(&mut self, id: BlobId) -> Result<(), OperationError> {
        self.write(|tx| {
            tx.execute(
                "UPDATE blobs SET quarantined = 1 WHERE blob_id = ?1 AND state = 'ready'",
                [id.as_bytes().as_slice()],
            )?;

            // A pin or delivery keeps its charge and evidence for the owner.
            super::retire(tx, id)
        })
    }

    // In-flight fills lose their epoch too. A subsequent online validation
    // restores relaxed reuse for exactly the selected response.
    pub(crate) fn begin_offline(&mut self) -> Result<(), OperationError> {
        self.write(|tx| {
            tx.execute(
                "UPDATE cache_metadata SET clear_epoch = clear_epoch + 1,
                 offline_epoch = clear_epoch + 1 WHERE singleton_id = 1",
                [],
            )?;

            Ok(())
        })
    }

    pub(crate) fn local_blob(
        &mut self,
        key: &str,
        offline: bool,
    ) -> Result<Option<BlobId>, OperationError> {
        self.read(|tx| match selected(tx, key, offline)? {
            Some((_, true)) => Err(corrupt()),
            Some((id, false)) => Ok(Some(id)),
            None => Ok(None),
        })
    }

    pub(crate) fn local_snapshot(
        &mut self,
        key: &str,
        offline: bool,
        id: BlobId,
    ) -> Result<Snapshot, OperationError> {
        self.read(|tx| {
            if selected(tx, key, offline)? != Some((id, false)) {
                return Err(OperationError::new(OperationFailure::StoreBusy));
            }

            let blob = id.as_bytes().as_slice();

            let mut statement = tx.prepare_cached(
                "SELECT d.delivery_id, d.state, d.accepted_at_ms, d.representation,
                 d.local_algorithm, d.local_checksum, d.byte_length, d.part_bytes, d.sha256
                 FROM deliveries d JOIN blobs b USING (blob_id)
                 WHERE d.blob_id = ?1 AND d.key = ?2 AND b.state = 'ready'
                 AND b.target_key = d.key AND d.byte_length = b.byte_length
                 AND b.delivery_id = d.delivery_id",
            )?;

            let mut rows = statement.query(params![blob, key.as_bytes()])?;

            if let Some(row) = rows.next()? {
                return Ok(Snapshot::Pending(Pending {
                    etag: delivery_etag(&super::delivery::hex(&row.get(8)?)),
                    delivery_id: row.get(0)?,
                    state: DeliveryState::parse(&row.get::<_, String>(1)?).ok_or_else(corrupt)?,
                    accepted_at: EpochMillis::new(row.get(2)?).map_err(|_| corrupt())?,
                    representation: row.get(3)?,
                    checksum: checksum(&row.get::<_, String>(4)?, &row.get::<_, String>(5)?)?,
                    body: Body {
                        blob_id: id,
                        length: bytes(row, 6)?,
                        part_bytes: bytes(row, 7)?,
                    },
                }));
            }

            let (response, length, digests) = tx.query_row(
                "SELECT coalesce(p.response_json, e.response_json), b.byte_length, b.block_digests
                 FROM blobs b LEFT JOIN cache_pins p USING (blob_id)
                 LEFT JOIN cache_entries e USING (blob_id)
                 WHERE b.blob_id = ?1 AND b.target_key = ?2
                 AND b.selector = '' AND b.state = 'ready'",
                params![blob, key.as_bytes()],
                |row| Ok((row.get::<_, String>(0)?, bytes(row, 1)?, row.get(2)?)),
            )?;

            let facts = Facts::cached(&response, None).ok_or_else(corrupt)?;

            if facts.content_length != length {
                return Err(corrupt());
            }

            Ok(Snapshot::Retained(
                Box::new(facts),
                Payload::Retained {
                    id,
                    length,
                    digests,
                },
            ))
        })
    }
}

pub(super) fn check_submission(
    tx: &Transaction<'_>,
    input: &super::delivery::Submission,
) -> Result<(), OperationError> {
    let key = input.key.as_bytes();

    if let Some(completion) = &input.completion {
        let current = tx
            .prepare_cached(
                "SELECT 1 FROM local_uploads WHERE key = ?1 AND upload_id = ?2
                 AND revision = ?3 AND delivery_id IS NULL",
            )?
            .exists(params![key, completion.upload_id, completion.revision])?;

        if !current {
            return Err(OperationError::new(OperationFailure::OperationAborted));
        }
    } else if tx
        .prepare_cached("SELECT 1 FROM local_uploads WHERE key = ?1")?
        .exists([key])?
    {
        return Err(super::delivery::conflict());
    }

    check_incumbent(tx, key)
}

fn check_incumbent(tx: &Transaction<'_>, key: &[u8]) -> Result<(), OperationError> {
    let known = tx
        .prepare_cached(
            "SELECT 1 FROM cache_metadata WHERE write_mode = 'WriteBack' AND (
                 EXISTS (SELECT 1 FROM cache_keys WHERE key = ?1 AND incumbent) OR
                 EXISTS (SELECT 1 FROM cache_entries WHERE key = ?1) OR
                 EXISTS (SELECT 1 FROM cache_pins WHERE key = ?1))",
        )?
        .exists([key])?;

    if known {
        return Err(super::delivery::conflict());
    }

    Ok(())
}

pub(super) fn finish_upload(
    tx: &Transaction<'_>,
    completion: &super::delivery::Completion,
    delivery_id: &str,
) -> Result<(), OperationError> {
    release_parts(tx, &completion.upload_id)?;

    let changed = tx.execute(
        "UPDATE local_uploads SET delivery_id = ?1, manifest = ?2
         WHERE upload_id = ?3 AND revision = ?4 AND delivery_id IS NULL",
        params![
            delivery_id,
            completion.manifest.as_slice(),
            completion.upload_id,
            completion.revision
        ],
    )?;

    if changed != 1 {
        return Err(OperationError::new(OperationFailure::OperationAborted));
    }

    Ok(())
}

fn release_parts(tx: &Transaction<'_>, upload_id: &str) -> Result<(), OperationError> {
    let mut statement =
        tx.prepare_cached("DELETE FROM local_parts WHERE upload_id = ?1 RETURNING blob_id")?;

    let mut rows = statement.query([upload_id])?;

    while let Some(row) = rows.next()? {
        super::retire(tx, BlobId::from_bytes(row.get(0)?))?;
    }

    Ok(())
}
